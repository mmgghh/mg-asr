#![cfg(unix)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use mg_asr_audio::{AudioError, AudioEvent, InputKind, InputSource, list_inputs, spawn_capture};
use serde_json::Value;

const PW_MONITOR_PROPS: &str =
    r#"{"stream.capture.sink":true,"node.dont-fallback":true,"node.dont-reconnect":true}"#;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
// Serializes tests that mutate PATH and FAKE_* environment variables.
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
                "mg-asr-system-capture-{tag}-{}-{id}-{nanos}",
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

// Declared after `lock_tests()` and `TempDir` so environment variables are
// restored before the temp dir is removed and the lock released.
struct EnvGuard {
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, &OsStr)]) -> Self {
        let mut previous = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            previous.push((*key, std::env::var_os(key)));
            // SAFETY: every test in this binary holds `TEST_LOCK` for the entire
            // lifetime of `EnvGuard` and serializes environment access.
            unsafe { std::env::set_var(key, value) };
        }
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: protected by `TEST_LOCK` held by the declaring test.
        unsafe {
            for (key, value) in self.previous.iter().rev() {
                match value {
                    Some(prev) => std::env::set_var(key, prev),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn tool_path(name: &str) -> String {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    panic!("required host tool {name} not found on PATH");
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write fake executable script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("make fake script executable");
    path
}

struct FakeAudio {
    bin_dir: PathBuf,
    state_dir: PathBuf,
    temp: TempDir,
}

impl FakeAudio {
    fn new(tag: &str) -> Self {
        let temp = TempDir::new(tag);
        let bin_dir = temp.path().join("bin");
        let state_dir = temp.path().join("state");
        fs::create_dir(&bin_dir).expect("create fake bin dir");
        fs::create_dir(&state_dir).expect("create fake state dir");

        let cat = tool_path("cat");
        let pactl_script = format!(
            r#"#!/bin/sh
state="$FAKE_STATE_DIR"
if [ "$#" -eq 1 ] && [ "$1" = "info" ]; then
  if [ -f "$state/info" ]; then
    {cat} "$state/info"
    exit 0
  fi
  exit 1
fi
if [ "$#" -eq 1 ] && [ "$1" = "get-default-source" ]; then
  if [ -f "$state/default_source" ]; then
    {cat} "$state/default_source"
    exit 0
  fi
  exit 1
fi
if [ "$#" -eq 1 ] && [ "$1" = "get-default-sink" ]; then
  if [ -f "$state/default_sink" ]; then
    {cat} "$state/default_sink"
    exit 0
  fi
  exit 1
fi
if [ "$#" -eq 4 ] && [ "$1" = "-f" ] && [ "$2" = "json" ] && [ "$3" = "list" ]; then
  case "$4" in
    sources) file="$state/sources_json" ;;
    sinks) file="$state/sinks_json" ;;
    *) exit 1 ;;
  esac
  if [ -f "$file" ]; then
    {cat} "$file"
    exit 0
  fi
  exit 1
fi
if [ "$#" -eq 3 ] && [ "$1" = "list" ] && [ "$2" = "short" ]; then
  case "$3" in
    sources) file="$state/sources_short" ;;
    sinks) file="$state/sinks_short" ;;
    *) exit 1 ;;
  esac
  if [ -f "$file" ]; then
    {cat} "$file"
    exit 0
  fi
  exit 1
fi
exit 1
"#
        );
        write_executable(&bin_dir, "pactl", &pactl_script);
        Self {
            bin_dir,
            state_dir,
            temp,
        }
    }

    fn add_pw_record(&self) {
        self.write_recorder("pw-record");
    }

    fn add_parecord(&self) {
        self.write_recorder("parecord");
    }

    fn write_recorder(&self, name: &str) {
        let cat = tool_path("cat");
        let sleep = tool_path("sleep");
        let script = format!(
            r#"#!/bin/sh
state="$FAKE_STATE_DIR"
tool="{name}"
printf '%s\n' "$tool" >> "$state/recorder_runs"
printf '%s' "$$" > "$state/$tool.pid"
if [ "$#" -gt 0 ]; then
  printf '%s\0' "$@" > "$state/$tool.argv"
else
  : > "$state/$tool.argv"
fi

mode="${{FAKE_REC_MODE:-stream}}"
if [ "$mode" = "exit_immediately" ]; then
  if [ -n "$FAKE_STDERR_TEXT" ]; then
    printf '%s\n' "$FAKE_STDERR_TEXT" >&2
  fi
  exit "${{FAKE_EXIT_CODE:-1}}"
fi

if [ "$mode" = "once_exit" ]; then
  if [ -n "$FAKE_PCM_FILE" ] && [ -f "$FAKE_PCM_FILE" ]; then
    {cat} "$FAKE_PCM_FILE"
  fi
  if [ -n "$FAKE_STDERR_TEXT" ]; then
    printf '%s\n' "$FAKE_STDERR_TEXT" >&2
  fi
  exit "${{FAKE_EXIT_CODE:-0}}"
fi

if [ -n "$FAKE_PCM_FILE" ] && [ -f "$FAKE_PCM_FILE" ]; then
  while :; do
    {cat} "$FAKE_PCM_FILE" || exit 1
  done
else
  while :; do
    {sleep} 1
  done
fi
"#
        );
        write_executable(&self.bin_dir, name, &script);
    }

    fn write_state(&self, name: &str, content: &str) {
        fs::write(self.state_dir.join(name), content).expect("write fake pactl state file");
    }

    fn write_pcm(&self, name: &str, samples: &[i16]) -> PathBuf {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let path = self.state_dir.join(name);
        fs::write(&path, bytes).expect("write PCM fixture");
        path
    }

    fn bin_path(&self) -> &OsStr {
        self.bin_dir.as_os_str()
    }

    fn argv_file(&self, tool: &str) -> PathBuf {
        self.state_dir.join(format!("{tool}.argv"))
    }

    fn pid_file(&self, tool: &str) -> PathBuf {
        self.state_dir.join(format!("{tool}.pid"))
    }

    fn recorder_runs(&self) -> Vec<String> {
        let path = self.state_dir.join("recorder_runs");
        match fs::read_to_string(&path) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
            Err(err) => panic!("read recorder_runs: {err}"),
        }
    }

    fn read_recorded_argv(&self, tool: &str) -> Vec<String> {
        // The fake script writes its argv file as its first action; spawn_capture
        // returns as soon as fork/exec succeeds, so wait for the write to land
        // before reading (immediate `stop()` would otherwise kill it pre-write).
        let path = self.argv_file(tool);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let ready = fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false);
            if ready {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {tool} to record argv at {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let raw = fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        assert_eq!(raw.last(), Some(&0), "argv record must end with NUL");
        raw[..raw.len() - 1]
            .split(|b| *b == 0)
            .map(|part| String::from_utf8(part.to_vec()).expect("UTF-8 argv element"))
            .collect()
    }
}

fn fake_env(fake: &FakeAudio) -> EnvGuard {
    EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
    ])
}

fn pipewire_info(default_sink: &str, default_source: &str) -> String {
    format!(
        "Server String: /run/user/1000/pulse/native\nServer Name: PulseAudio (on PipeWire 1.2.7)\nServer Version: 15.0.0\nDefault Sink: {default_sink}\nDefault Source: {default_source}\n"
    )
}

fn pulse_info(default_sink: &str, default_source: &str) -> String {
    format!(
        "Server String: /run/user/1000/pulse/native\nServer Name: pulseaudio\nServer Version: 17.0\nDefault Sink: {default_sink}\nDefault Source: {default_source}\n"
    )
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn expect_chunk(rx: &Receiver<AudioEvent>) -> Vec<f32> {
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(AudioEvent::Chunk(chunk)) => chunk,
        other => panic!("expected AudioEvent::Chunk, got {other:?}"),
    }
}

fn assert_no_control_chars(text: &str) {
    assert!(
        !text.chars().any(char::is_control),
        "message contains control characters: {text:?}"
    );
}

fn assert_reaped(pid: u32) {
    let proc_entry = PathBuf::from(format!("/proc/{pid}"));
    assert!(
        !proc_entry.exists(),
        "child process {pid} must be dead and reaped"
    );
}

fn read_pid_file(path: &Path) -> u32 {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("read pid file {}: {err}", path.display()));
    text.trim()
        .parse::<u32>()
        .unwrap_or_else(|err| panic!("parse pid from {text:?}: {err}"))
}

#[test]
fn inventory_lists_sinks_with_kind_default_and_system_audio_labels() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("inventory-json");
    fake.write_state(
        "sources_json",
        r#"[
          {"name":"alsa_input.pci.analog-stereo","description":"Built-in Mic","monitor_of_sink":null},
          {"name":"alsa_output.pci.analog-stereo.monitor","description":"Monitor of Speakers","monitor_of_sink":0}
        ]"#,
    );
    fake.write_state(
        "sinks_json",
        r#"[
          {"name":"alsa_output.pci.analog-stereo","description":"Built-in Audio Analog Stereo","properties":{"device.description":"Prop Desc Ignored"}},
          {"name":"bluez_output.bt.a2dp","description":"","properties":{"device.description":"WH-1000XM5"}},
          {"name":"alsa_output.usb-dac","description":""}
        ]"#,
    );
    fake.write_state("default_source", "alsa_input.pci.analog-stereo\n");
    fake.write_state("default_sink", "bluez_output.bt.a2dp\n");
    fake.write_state(
        "info",
        &pipewire_info(
            "alsa_output.pci.analog-stereo",
            "alsa_input.pci.analog-stereo",
        ),
    );
    let _env = fake_env(&fake);

    let inputs = list_inputs().expect("inventory lists microphones and sinks");
    let mics: Vec<_> = inputs
        .iter()
        .filter(|d| d.kind == InputKind::Microphone)
        .collect();
    let sinks: Vec<_> = inputs
        .iter()
        .filter(|d| d.kind == InputKind::SystemOutput)
        .collect();

    assert_eq!(
        mics.len(),
        1,
        "monitor sources must not appear as microphones"
    );
    assert_eq!(mics[0].id, "alsa_input.pci.analog-stereo");
    assert!(mics[0].is_default);

    assert_eq!(sinks.len(), 3, "expected 3 sinks, got {sinks:?}");
    assert_eq!(sinks[0].id, "alsa_output.pci.analog-stereo");
    assert_eq!(
        sinks[0].label,
        "System audio — Built-in Audio Analog Stereo"
    );
    assert!(!sinks[0].is_default);

    assert_eq!(sinks[1].id, "bluez_output.bt.a2dp");
    assert_eq!(sinks[1].label, "System audio — WH-1000XM5");
    assert!(
        sinks[1].is_default,
        "get-default-sink must mark default sink"
    );

    assert_eq!(sinks[2].id, "alsa_output.usb-dac");
    assert_eq!(sinks[2].label, "System audio — alsa_output.usb-dac");
    assert!(!sinks[2].is_default);

    for device in &inputs {
        assert!(
            !device.label.to_lowercase().contains("all system audio"),
            "labels must never say 'all system audio': {}",
            device.label
        );
    }
}

#[test]
fn inventory_sinks_short_fallback_and_default_sink_from_info() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("inventory-short-sinks");
    fake.write_state(
        "sources_short",
        "10\tmic0\tPipeWire\ts16le 1ch 16000Hz\tRUNNING\n",
    );
    // Invalid JSON forces short-format fallback for sinks; get-default-sink is
    // unavailable so default sink comes from `pactl info` `Default Sink:`.
    fake.write_state("sinks_json", "not json");
    fake.write_state(
        "sinks_short",
        "20\talsa_output.hdmi\trust-pulseaudio\ts32le 2ch 48000Hz\tRUNNING\n\
         21\talsa_output.usb\trust-pulseaudio\ts24le 2ch 48000Hz\tIDLE\n",
    );
    fake.write_state("default_source", "mic0\n");
    fake.write_state("info", &pulse_info("alsa_output.usb", "mic0"));
    let _env = fake_env(&fake);

    let inputs = list_inputs().expect("inventory with short sinks fallback");
    let sinks: Vec<_> = inputs
        .iter()
        .filter(|d| d.kind == InputKind::SystemOutput)
        .collect();
    assert_eq!(sinks.len(), 2, "got {sinks:?}");
    assert_eq!(sinks[0].id, "alsa_output.hdmi");
    assert_eq!(sinks[0].kind, InputKind::SystemOutput);
    assert!(!sinks[0].is_default);
    assert_eq!(sinks[1].id, "alsa_output.usb");
    assert_eq!(sinks[1].label, "System audio — alsa_output.usb");
    assert!(
        sinks[1].is_default,
        "Default Sink from pactl info must be used"
    );
}

#[test]
fn pipewire_specific_sink_uses_exact_target_monitor_properties_and_pcm_conversion() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pw-specific-sink");
    fake.add_pw_record();
    fake.add_parecord();
    fake.write_state(
        "info",
        &pipewire_info("alsa_output.pci.analog-stereo", "mic0"),
    );
    let samples: Vec<i16> = (0..3_200i32)
        .map(|i| ((i * 31) % 60000 - 30000) as i16)
        .collect();
    let pcm = fake.write_pcm("tone.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
    ]);

    let (handle, rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some("alsa_output.pci.analog-stereo".to_owned()),
    })
    .expect("spawn PipeWire specific system-output capture");

    let first = expect_chunk(&rx);
    let second = expect_chunk(&rx);
    assert_eq!(first.len(), 1600);
    assert_eq!(second.len(), 1600);
    assert!((first[10] - f32::from(samples[10]) / 32768.0).abs() < 1e-6);

    let argv = fake.read_recorded_argv("pw-record");
    handle.stop();
    let expected: Vec<String> = strings(&[
        "--raw",
        "--format=s16",
        "--rate=16000",
        "--channels=1",
        "--target",
        "alsa_output.pci.analog-stereo",
        "-P",
        PW_MONITOR_PROPS,
        "-",
    ]);
    assert_eq!(argv, expected, "exact PipeWire monitor argv required");

    let props: Value = serde_json::from_str(&argv[7]).expect("-P value must be JSON");
    assert_eq!(props["stream.capture.sink"], Value::Bool(true));
    assert_eq!(props["node.dont-fallback"], Value::Bool(true));
    assert_eq!(props["node.dont-reconnect"], Value::Bool(true));

    assert_eq!(
        fake.recorder_runs(),
        strings(&["pw-record"]),
        "only pw-record may run, never parecord"
    );
}

#[test]
fn pipewire_default_sink_resolves_at_start_not_inventory_time() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pw-default-at-start");
    fake.add_pw_record();
    fake.write_state(
        "sinks_json",
        r#"[
          {"name":"sink.a","description":"Sink A"},
          {"name":"sink.b","description":"Sink B"}
        ]"#,
    );
    fake.write_state("sources_json", r#"[{"name":"mic0","description":"Mic 0"}]"#);
    fake.write_state("default_sink", "sink.a\n");
    fake.write_state("info", &pipewire_info("sink.a", "mic0"));
    let _env = fake_env(&fake);

    // Inventory sees default sink.a, but default-sink changes before Start.
    let _ = list_inputs().expect("initial inventory");
    fake.write_state("default_sink", "sink.b\n");

    let (handle, _rx) = spawn_capture(InputSource::SystemOutput { sink: None })
        .expect("spawn PipeWire default system output");
    let argv = fake.read_recorded_argv("pw-record");
    handle.stop();
    assert_eq!(
        argv,
        strings(&[
            "--raw",
            "--format=s16",
            "--rate=16000",
            "--channels=1",
            "--target",
            "sink.b",
            "-P",
            PW_MONITOR_PROPS,
            "-",
        ])
    );
}

#[test]
fn pipewire_default_sink_falls_back_to_pactl_info() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pw-default-info");
    fake.add_pw_record();
    fake.write_state("info", &pipewire_info("bluez_output.headset.a2dp", "mic0"));
    let _env = fake_env(&fake);

    let (handle, _rx) = spawn_capture(InputSource::SystemOutput { sink: None })
        .expect("resolve default sink from pactl info");
    let argv = fake.read_recorded_argv("pw-record");
    handle.stop();
    let target_pos = argv.iter().position(|a| a == "--target").expect("--target");
    assert_eq!(argv[target_pos + 1], "bluez_output.headset.a2dp");
    assert_eq!(argv.last().map(String::as_str), Some("-"));
}

#[test]
fn pipewire_default_sink_resolution_failure_errors_without_spawning_recorder() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pw-default-unresolved");
    fake.add_pw_record();
    fake.add_parecord();
    // PipeWire server detected, pw-record present, but no Default Sink anywhere.
    fake.write_state(
        "info",
        "Server Name: PulseAudio (on PipeWire 1.2.7)\nDefault Source: mic0\n",
    );
    let _env = fake_env(&fake);

    match spawn_capture(InputSource::SystemOutput { sink: None }) {
        Err(err @ AudioError::Unavailable(_)) => {
            assert_no_control_chars(&err.to_string());
            assert!(err.to_string().contains("sink"));
        }
        other => panic!("expected Unavailable when default sink cannot be resolved, got {other:?}"),
    }

    assert!(
        fake.recorder_runs().is_empty(),
        "must never spawn a recorder (capturing microphone/default source) when default sink resolution fails; runs: {:?}",
        fake.recorder_runs()
    );

    // Empty sink string must also fail visibly rather than silently targeting default.
    match spawn_capture(InputSource::SystemOutput {
        sink: Some("   ".to_owned()),
    }) {
        Err(AudioError::Unavailable(_)) => {}
        other => panic!("expected Unavailable for blank sink name, got {other:?}"),
    }
    assert!(fake.recorder_runs().is_empty());
}

#[test]
fn pulse_specific_sink_uses_dot_monitor_and_no_positional_output_file() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pulse-specific-sink");
    fake.add_parecord();
    // pw-record intentionally not installed: Pulse backend selected.
    fake.write_state(
        "info",
        &pulse_info(
            "alsa_output.pci.analog-stereo",
            "alsa_input.pci.analog-stereo",
        ),
    );
    let _env = fake_env(&fake);

    let (handle, _rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some("alsa_output.usb-headset".to_owned()),
    })
    .expect("spawn Pulse specific sink monitor");
    let argv = fake.read_recorded_argv("parecord");
    handle.stop();
    assert_eq!(
        argv,
        strings(&[
            "--raw",
            "--device=alsa_output.usb-headset.monitor",
            "--rate=16000",
            "--channels=1",
            "--format=s16le",
            "--client-name=mg-asr",
            "--stream-name=mg-asr",
        ])
    );
    for arg in &argv {
        assert!(
            arg.starts_with("--"),
            "parecord must not receive a positional output filename or bare target: {argv:?}"
        );
        assert!(!arg.contains("@DEFAULT_SOURCE@"));
    }
    assert!(fake.recorder_runs().contains(&"parecord".to_owned()));
    assert_eq!(fake.recorder_runs(), strings(&["parecord"]));
}

#[test]
fn pulse_only_default_uses_default_monitor_macro() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pulse-default-monitor");
    fake.add_parecord();
    fake.write_state("info", &pulse_info("sink0", "source0"));
    // Even without get-default-sink file, @DEFAULT_MONITOR@ is passed to parecord.
    let _env = fake_env(&fake);

    let (handle, _rx) = spawn_capture(InputSource::SystemOutput { sink: None })
        .expect("spawn Pulse default monitor");
    let argv = fake.read_recorded_argv("parecord");
    handle.stop();
    assert_eq!(
        argv,
        strings(&[
            "--raw",
            "--device=@DEFAULT_MONITOR@",
            "--rate=16000",
            "--channels=1",
            "--format=s16le",
            "--client-name=mg-asr",
            "--stream-name=mg-asr",
        ])
    );
    assert_eq!(fake.recorder_runs(), strings(&["parecord"]));
}

#[test]
fn pipewire_server_without_pw_record_falls_back_to_parecord_monitor() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pw-pulse-fallback");
    // Server reports PipeWire, pw-record missing -> parecord fallback with <sink>.monitor.
    fake.add_parecord();
    fake.write_state("info", &pipewire_info("alsa_output.pci", "mic0"));
    let _env = fake_env(&fake);

    let (handle, _rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some("alsa_output.pci".to_owned()),
    })
    .expect("fallback to parecord when pw-record missing");
    let argv = fake.read_recorded_argv("parecord");
    handle.stop();
    assert!(argv.contains(&"--device=alsa_output.pci.monitor".to_owned()));
    assert!(!argv.iter().any(|a| a.contains("@DEFAULT_SOURCE@")));
}

#[test]
fn sink_removal_child_exit_emits_source_lost_once_without_reopen() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("sink-removed");
    fake.add_pw_record();
    fake.add_parecord();
    fake.write_state("info", &pipewire_info("bt_sink", "mic0"));
    let samples: Vec<i16> = (0..3_200).map(|i| (i % 1000) as i16).collect();
    let pcm = fake.write_pcm("burst.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
        ("FAKE_REC_MODE", OsStr::new("once_exit")),
        ("FAKE_EXIT_CODE", OsStr::new("1")),
        ("FAKE_STDERR_TEXT", OsStr::new("Device removed")),
    ]);

    let (handle, rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some("bt_sink".to_owned()),
    })
    .expect("spawn capture before simulated sink removal");

    let mut events = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(4)) {
            Ok(ev) => events.push(ev),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                panic!("capture did not close after SourceLost: {events:?}")
            }
        }
    }

    assert_eq!(
        events.len(),
        3,
        "expected 2 chunks then exactly one SourceLost, got {events:?}"
    );
    assert!(matches!(events[0], AudioEvent::Chunk(_)));
    assert!(matches!(events[1], AudioEvent::Chunk(_)));
    match &events[2] {
        AudioEvent::SourceLost(message) => {
            assert!(!message.trim().is_empty());
            assert_no_control_chars(message);
        }
        other => panic!("expected SourceLost as final event, got {other:?}"),
    }

    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fake.recorder_runs(),
        strings(&["pw-record"]),
        "must never reopen or switch devices after SourceLost"
    );
    let pid = read_pid_file(&fake.pid_file("pw-record"));
    assert_reaped(pid);
    handle.stop();
}

#[test]
fn missing_tools_return_clear_unavailable_errors() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("missing-tools");
    let empty_bin = fake.temp.path().join("empty-bin");
    fs::create_dir(&empty_bin).expect("create empty bin dir");
    let _env = EnvGuard::set(&[
        ("PATH", empty_bin.as_os_str()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
    ]);

    for source in [
        InputSource::SystemOutput {
            sink: Some("sink0".to_owned()),
        },
        InputSource::SystemOutput { sink: None },
    ] {
        match spawn_capture(source) {
            Err(err @ AudioError::Unavailable(_)) => assert_no_control_chars(&err.to_string()),
            other => panic!("expected Unavailable with empty PATH, got {other:?}"),
        }
    }
    assert!(fake.recorder_runs().is_empty());
}

#[test]
fn hostile_sink_names_and_default_names_pass_verbatim_without_shell_injection() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("hostile-sink");
    fake.add_pw_record();
    fake.add_parecord();
    fake.write_state("info", &pipewire_info("sink.safe", "mic0"));
    let _env = fake_env(&fake);

    let marker = fake.state_dir.join("PWNED_MARKER");
    let hostile = format!(
        "evil sink; touch {} ; $(touch {}.sub) `touch {}.tick` -P --device=@DEFAULT_SOURCE@ \"q\"",
        marker.display(),
        marker.display(),
        marker.display()
    );

    // PipeWire specific sink: target must be one argv element right after --target.
    let _ = fs::remove_file(fake.argv_file("pw-record"));
    let (handle, _rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some(hostile.clone()),
    })
    .expect("spawn PipeWire capture with hostile sink string");
    let argv = fake.read_recorded_argv("pw-record");
    handle.stop();
    let pos = argv.iter().position(|a| a == "--target").expect("--target");
    assert_eq!(argv[pos + 1], hostile);
    assert_eq!(
        argv[pos + 2],
        "-P",
        "-P must stay in its own fixed position after target"
    );
    assert_eq!(argv[pos + 3], PW_MONITOR_PROPS);
    assert_eq!(argv.last().map(String::as_str), Some("-"));
    assert_eq!(argv.len(), 9);

    // PipeWire default sink resolved from hostile `pactl get-default-sink` output.
    fake.write_state("default_sink", &format!("{hostile}\n"));
    let _ = fs::remove_file(fake.argv_file("pw-record"));
    let (handle, _rx) = spawn_capture(InputSource::SystemOutput { sink: None })
        .expect("spawn PipeWire capture with hostile default sink");
    let argv = fake.read_recorded_argv("pw-record");
    handle.stop();
    assert_eq!(argv[pos + 1], hostile);

    // Leading-dash sink name must still be a distinct target argv element.
    let _ = fs::remove_file(fake.argv_file("pw-record"));
    let (handle, _rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some("-P".to_owned()),
    })
    .expect("spawn PipeWire capture with leading-dash sink");
    let argv = fake.read_recorded_argv("pw-record");
    handle.stop();
    assert_eq!(argv[pos], "--target");
    assert_eq!(argv[pos + 1], "-P");
    assert_eq!(argv[pos + 2], "-P");

    // Pulse hostile sink name becomes one --device=<sink>.monitor element.
    // Use a separate Pulse-only FakeAudio (no pw-record) and its own env guard.
    drop(_env);
    let pulse_fake = FakeAudio::new("hostile-sink-pulse");
    pulse_fake.add_parecord();
    pulse_fake.write_state("info", &pulse_info("sink0", "mic0"));
    let _pulse_env = fake_env(&pulse_fake);
    let (handle, _rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some(hostile.clone()),
    })
    .expect("spawn Pulse capture with hostile sink string");
    let pulse_argv = pulse_fake.read_recorded_argv("parecord");
    handle.stop();
    let dev_arg = format!("--device={hostile}.monitor");
    assert!(pulse_argv.contains(&dev_arg));
    assert_eq!(pulse_argv.len(), 7);

    assert!(
        !marker.exists()
            && !PathBuf::from(format!("{}.sub", marker.display())).exists()
            && !PathBuf::from(format!("{}.tick", marker.display())).exists(),
        "shell injection via sink name must never execute"
    );
}

#[test]
fn stop_on_system_output_does_not_emit_source_lost() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("intentional-stop");
    fake.add_parecord();
    fake.write_state("info", &pulse_info("sink0", "mic0"));
    let _env = fake_env(&fake);

    let (handle, rx) = spawn_capture(InputSource::SystemOutput {
        sink: Some("sink0".to_owned()),
    })
    .expect("spawn Pulse system capture");
    std::thread::sleep(Duration::from_millis(100));
    handle.stop();

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(
            Instant::now() < deadline,
            "channel did not close after stop"
        );
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(AudioEvent::SourceLost(msg)) => panic!("unexpected SourceLost on stop: {msg}"),
            Ok(_) => continue,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}
