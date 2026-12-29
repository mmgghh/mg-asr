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
use mg_asr_audio::{
    AudioError, AudioEvent, InputDevice, InputKind, InputSource, list_inputs, spawn_capture,
};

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
                "mg-asr-capture-{tag}-{}-{id}-{nanos}",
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

// Declared after `lock_tests()` and `TempDir` in every test so environment
// variables are restored before the temp dir is removed and the lock released.
struct EnvGuard {
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, &OsStr)]) -> Self {
        let mut previous = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            previous.push((*key, std::env::var_os(key)));
            // SAFETY: every test in this binary holds `TEST_LOCK` for the entire
            // lifetime of `EnvGuard`, and no other thread in this process reads or
            // writes environment variables without holding `TEST_LOCK`.
            unsafe { std::env::set_var(key, value) };
        }
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: protected by `TEST_LOCK` held by the declaring test; see above.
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
  if [ -f "$state/info.exit" ]; then
    exit "$(cat "$state/info.exit")"
  fi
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
if [ "$#" -eq 4 ] && [ "$1" = "-f" ] && [ "$2" = "json" ] && [ "$3" = "list" ] && [ "$4" = "sources" ]; then
  if [ -f "$state/sources_json" ]; then
    {cat} "$state/sources_json"
    exit 0
  fi
  exit 1
fi
if [ "$#" -eq 3 ] && [ "$1" = "list" ] && [ "$2" = "short" ] && [ "$3" = "sources" ]; then
  if [ -f "$state/sources_short" ]; then
    {cat} "$state/sources_short"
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
        let dd = tool_path("dd");
        let sleep = tool_path("sleep");
        let script = format!(
            r#"#!/bin/sh
state="$FAKE_STATE_DIR"
tool="{name}"
printf '%s' "$$" > "$state/$tool.pid"
if [ "$#" -gt 0 ]; then
  printf '%s\0' "$@" > "$state/$tool.argv"
else
  : > "$state/$tool.argv"
fi

if [ "$FAKE_STDERR_FLOOD" = "1" ]; then
  (
    while :; do
      printf '0123456789abcdef0123456789abcdef fake stderr flood line\n' >&2 || exit 0
    done
  ) &
fi

mode="${{FAKE_REC_MODE:-stream}}"
if [ "$mode" = "exit_immediately" ]; then
  if [ -n "$FAKE_STDERR_TEXT" ]; then
    printf '%s\n' "$FAKE_STDERR_TEXT" >&2
  fi
  exit "${{FAKE_EXIT_CODE:-1}}"
fi

if [ -n "$FAKE_PCM_FILE" ] && [ -f "$FAKE_PCM_FILE" ]; then
  if [ "$mode" = "once_exit" ]; then
    {cat} "$FAKE_PCM_FILE"
    exit "${{FAKE_EXIT_CODE:-0}}"
  fi
  if [ "$mode" = "dd_bs3_exit" ]; then
    {dd} if="$FAKE_PCM_FILE" bs=3 status=none
    exit 0
  fi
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

    fn pid_file(&self, tool: &str) -> PathBuf {
        self.state_dir.join(format!("{tool}.pid"))
    }

    fn argv_file(&self, tool: &str) -> PathBuf {
        self.state_dir.join(format!("{tool}.argv"))
    }

    fn read_recorded_argv(&self, tool: &str) -> Vec<String> {
        let path = self.argv_file(tool);
        let raw = fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        if raw.is_empty() {
            return Vec::new();
        }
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

fn recv_event(rx: &Receiver<AudioEvent>, timeout: Duration) -> AudioEvent {
    rx.recv_timeout(timeout)
        .expect("expected capture event before timeout")
}

fn expect_chunk(rx: &Receiver<AudioEvent>, timeout: Duration) -> Vec<f32> {
    match recv_event(rx, timeout) {
        AudioEvent::Chunk(chunk) => chunk,
        other => panic!("expected AudioEvent::Chunk, got {other:?}"),
    }
}

fn read_pid_file(path: &Path) -> u32 {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("read pid file {}: {err}", path.display()));
    text.trim()
        .parse::<u32>()
        .unwrap_or_else(|err| panic!("parse pid from {text:?}: {err}"))
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for file {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_reaped(pid: u32) {
    let proc_entry = PathBuf::from(format!("/proc/{pid}"));
    assert!(
        !proc_entry.exists(),
        "child process {pid} must be dead and reaped (no live process or zombie at {})",
        proc_entry.display()
    );
}

fn assert_receiver_disconnects(rx: &Receiver<AudioEvent>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("capture channel did not disconnect after all senders exited");
        match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(_) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => continue,
        }
    }
}

fn sample_pattern(count: usize) -> Vec<i16> {
    let specials = [0i16, 32767, -32768, 16384, -16384, 1, -1, 12345, -23456];
    (0..count)
        .map(|i| {
            if i < specials.len() {
                specials[i]
            } else {
                ((i.wrapping_mul(97) % 65536) as u16).cast_signed()
            }
        })
        .collect()
}

fn assert_amplitudes(chunk: &[f32], expected_s16: &[i16]) {
    assert_eq!(chunk.len(), expected_s16.len());
    for (idx, (got, want_s16)) in chunk.iter().zip(expected_s16.iter()).enumerate() {
        let want = f32::from(*want_s16) / 32768.0;
        assert!(
            (got - want).abs() < 1e-6,
            "sample {idx}: got {got}, expected {want} (from s16 {want_s16})"
        );
        assert!(
            (-1.0..=1.0).contains(got),
            "sample {idx} = {got} outside [-1, 1]"
        );
    }
}

fn assert_no_control_chars(text: &str) {
    assert!(
        !text.chars().any(char::is_control),
        "message contains control characters: {text:?}"
    );
}

fn pipewire_info(default_source: &str) -> String {
    format!(
        "Server String: /run/user/1000/pulse/native\nServer Name: PulseAudio (on PipeWire 1.2.7)\nServer Version: 15.0.0\nDefault Sink: alsa_output.pci.analog-stereo\nDefault Source: {default_source}\n"
    )
}

#[test]
fn serde_roundtrip_shared_input_types() {
    let source = InputSource::Microphone {
        device: Some("alsa_input.usb".to_owned()),
    };
    let json = serde_json::to_string(&source).expect("serialize InputSource");
    let back: InputSource = serde_json::from_str(&json).expect("deserialize InputSource");
    assert_eq!(source, back);

    let device = InputDevice {
        id: "alsa_input.usb".to_owned(),
        label: "USB Microphone".to_owned(),
        kind: InputKind::Microphone,
        is_default: true,
    };
    let json = serde_json::to_string(&device).expect("serialize InputDevice");
    let back: InputDevice = serde_json::from_str(&json).expect("deserialize InputDevice");
    assert_eq!(device, back);
}

#[test]
fn inventory_json_parses_sources_marks_default_and_lists_only_microphones() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("json-sources");
    fake.write_state(
        "sources_json",
        r#"[
          {"index":0,"name":"alsa_output.pci.analog-stereo.monitor","description":"Monitor of Built-in Audio","monitor_of_sink":0},
          {"index":1,"name":"internal.monitor.hidden","description":"Monitor-like entry with explicit monitor_of_sink","monitor_of_sink":4},
          {"index":2,"name":"alsa_input.pci.analog-stereo","description":"Built-in Audio Analog Stereo","monitor_of_sink":null},
          {"index":3,"name":"alsa_input.usb-mic.analog-stereo","description":"USB Condenser Microphone","monitor_of_sink":null,"properties":{"device.description":"USB Condenser Microphone"}}
        ]"#,
    );
    fake.write_state("info", &pipewire_info("alsa_input.usb-mic.analog-stereo"));
    let _env = fake_env(&fake);

    let inputs = list_inputs().expect("list microphone inputs from JSON sources");
    assert_eq!(
        inputs.len(),
        2,
        "expected only 2 microphones, got {inputs:?}"
    );
    assert!(inputs.iter().all(|d| d.kind == InputKind::Microphone));

    assert_eq!(inputs[0].id, "alsa_input.pci.analog-stereo");
    assert_eq!(inputs[0].label, "Built-in Audio Analog Stereo");
    assert!(!inputs[0].is_default);

    assert_eq!(inputs[1].id, "alsa_input.usb-mic.analog-stereo");
    assert_eq!(inputs[1].label, "USB Condenser Microphone");
    assert!(
        inputs[1].is_default,
        "default source from pactl info must be marked"
    );
}

#[test]
fn inventory_uses_get_default_source_and_label_fallback() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("default-source-cmd");
    fake.write_state(
        "sources_json",
        r#"[
          {"name":"mic_a","description":"","properties":{"device.description":"Property Description Mic A"}},
          {"name":"mic_b"}
        ]"#,
    );
    fake.write_state("default_source", "mic_b\n");
    fake.write_state("info", &pipewire_info("mic_a"));
    let _env = fake_env(&fake);

    let inputs = list_inputs().expect("list inputs");
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].label, "Property Description Mic A");
    assert_eq!(inputs[1].label, "mic_b");
    assert!(!inputs[0].is_default);
    assert!(
        inputs[1].is_default,
        "get-default-source must take precedence"
    );
}

#[test]
fn inventory_falls_back_to_short_sources_when_json_unavailable_or_invalid() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("short-sources");
    // Invalid JSON with success status forces the short-format fallback.
    fake.write_state("sources_json", "{ this is not valid json");
    fake.write_state(
        "sources_short",
        "51\talsa_input.pci.analog-stereo\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED\n\
         52\talsa_input.usb-headset\tPipeWire\ts16le 1ch 16000Hz\tRUNNING\n\
         53\talsa_output.pci.analog-stereo.monitor\tPipeWire\ts16le 2ch 48000Hz\tIDLE\n\
         \n",
    );
    fake.write_state("info", &pipewire_info("alsa_input.usb-headset"));
    let _env = fake_env(&fake);

    let inputs = list_inputs().expect("fallback to pactl list short sources");
    assert_eq!(
        inputs.len(),
        2,
        "short fallback must exclude monitors: {inputs:?}"
    );
    assert_eq!(inputs[0].id, "alsa_input.pci.analog-stereo");
    assert_eq!(inputs[0].label, "alsa_input.pci.analog-stereo");
    assert!(!inputs[0].is_default);
    assert_eq!(inputs[1].id, "alsa_input.usb-headset");
    assert!(inputs[1].is_default);
    assert!(inputs.iter().all(|d| d.kind == InputKind::Microphone));
}

#[test]
fn inventory_missing_pactl_returns_unavailable() {
    let _lock = lock_tests();
    let temp = TempDir::new("no-pactl");
    let bin = temp.path().join("empty-bin");
    fs::create_dir(&bin).expect("create empty bin");
    let _env = EnvGuard::set(&[("PATH", bin.as_os_str())]);

    match list_inputs() {
        Err(err @ AudioError::Unavailable(_)) => assert_no_control_chars(&err.to_string()),
        other => panic!("expected AudioError::Unavailable without pactl, got {other:?}"),
    }
}

#[test]
fn pipewire_capture_yields_1600_sample_f32_chunks_and_exact_default_args() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pw-chunks");
    fake.add_pw_record();
    fake.add_parecord();
    fake.write_state("info", &pipewire_info("alsa_input.pci.analog-stereo"));
    let samples = sample_pattern(3_200);
    let pcm = fake.write_pcm("tone.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
    ]);

    let (handle, rx) = spawn_capture(InputSource::Microphone { device: None })
        .expect("spawn default PipeWire microphone capture");
    let first = expect_chunk(&rx, Duration::from_secs(3));
    let second = expect_chunk(&rx, Duration::from_secs(3));
    assert_amplitudes(&first, &samples[..1600]);
    assert_amplitudes(&second, &samples[1600..]);

    let expected_argv: Vec<String> = ["--raw", "--format=s16", "--rate=16000", "--channels=1", "-"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(fake.read_recorded_argv("pw-record"), expected_argv);
    assert!(
        !fake.argv_file("parecord").exists(),
        "parecord must not be spawned when native PipeWire is selected"
    );

    handle.stop();
    let pid = read_pid_file(&fake.pid_file("pw-record"));
    assert_reaped(pid);
}

#[test]
fn capture_reassembles_partial_two_byte_samples_across_reads() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("partial-s16");
    fake.add_pw_record();
    fake.write_state("info", &pipewire_info("mic0"));
    let samples = sample_pattern(3_200);
    let pcm = fake.write_pcm("odd-blocks.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
        ("FAKE_REC_MODE", OsStr::new("dd_bs3_exit")),
    ]);

    let (handle, rx) =
        spawn_capture(InputSource::Microphone { device: None }).expect("spawn dd bs=3 capture");
    let c1 = expect_chunk(&rx, Duration::from_secs(3));
    let c2 = expect_chunk(&rx, Duration::from_secs(3));
    assert_amplitudes(&c1, &samples[..1600]);
    assert_amplitudes(&c2, &samples[1600..]);

    // Clean EOF after child exit yields SourceLost once, after the audio chunks.
    match recv_event(&rx, Duration::from_secs(3)) {
        AudioEvent::SourceLost(message) => {
            assert!(!message.is_empty());
            assert_no_control_chars(&message);
        }
        other => panic!("expected SourceLost after capture child exit, got {other:?}"),
    }

    handle.stop();
    let pid = read_pid_file(&fake.pid_file("pw-record"));
    assert_reaped(pid);
}

#[test]
fn selected_microphone_is_one_argv_element_without_shell_evaluation() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("device-argv");
    fake.add_pw_record();
    fake.write_state("info", &pipewire_info("alsa_input.pci.analog-stereo"));
    let samples = sample_pattern(1_600);
    let pcm = fake.write_pcm("device-tone.s16le", &samples);
    let marker1 = fake.temp.path().join("pwned_one");
    let marker2 = fake.temp.path().join("pwned_two");
    let device = format!(
        "alsa_input.custom mic;touch '{}' && $(touch '{}') 'quoted' -rf",
        marker1.display(),
        marker2.display()
    );
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
    ]);

    let (handle, rx) = spawn_capture(InputSource::Microphone {
        device: Some(device.clone()),
    })
    .expect("spawn capture with selected device");
    let chunk = expect_chunk(&rx, Duration::from_secs(3));
    assert_eq!(chunk.len(), 1600);

    let expected_argv = vec![
        "--raw".to_owned(),
        "--format=s16".to_owned(),
        "--rate=16000".to_owned(),
        "--channels=1".to_owned(),
        "--target".to_owned(),
        device,
        "-".to_owned(),
    ];
    assert_eq!(fake.read_recorded_argv("pw-record"), expected_argv);
    assert!(
        !marker1.exists(),
        "shell metacharacters must never be evaluated"
    );
    assert!(
        !marker2.exists(),
        "command substitution must never be evaluated"
    );

    handle.stop();
}

#[test]
fn pulse_backend_used_when_server_not_pipewire_and_device_arg_format() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pulse-args");
    fake.add_pw_record();
    fake.add_parecord();
    fake.write_state(
        "info",
        "Server Name: pulseaudio\nDefault Source: alsa_input.pci.analog-stereo\n",
    );
    let samples = sample_pattern(3_200);
    let pcm = fake.write_pcm("pulse-tone.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
    ]);

    // Default Pulse microphone.
    let (handle_default, rx_default) = spawn_capture(InputSource::Microphone { device: None })
        .expect("spawn default Pulse microphone");
    assert_eq!(
        expect_chunk(&rx_default, Duration::from_secs(3)).len(),
        1600
    );
    let expected_default: Vec<String> = [
        "--raw",
        "--device=@DEFAULT_SOURCE@",
        "--rate=16000",
        "--channels=1",
        "--format=s16le",
        "--client-name=mg-asr",
        "--stream-name=mg-asr",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(fake.read_recorded_argv("parecord"), expected_default);
    assert!(
        !fake.argv_file("pw-record").exists(),
        "pw-record must not run when server is not PipeWire"
    );
    handle_default.stop();

    // Selected Pulse source uses --device=<selected>.
    let selected = "alsa_input.usb-headset source;touch nope";
    let (handle_sel, rx_sel) = spawn_capture(InputSource::Microphone {
        device: Some(selected.to_owned()),
    })
    .expect("spawn selected Pulse microphone");
    assert_eq!(expect_chunk(&rx_sel, Duration::from_secs(3)).len(), 1600);
    let mut expected_sel = expected_default.clone();
    expected_sel[1] = format!("--device={selected}");
    assert_eq!(fake.read_recorded_argv("parecord"), expected_sel);
    handle_sel.stop();

    let pid = read_pid_file(&fake.pid_file("parecord"));
    assert_reaped(pid);
}

#[test]
fn pipewire_server_without_pw_record_falls_back_to_parecord() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("pw-fallback-pulse");
    // Deliberately do NOT create pw-record; only pactl and parecord exist on PATH.
    fake.add_parecord();
    fake.write_state("info", &pipewire_info("alsa_input.pci.analog-stereo"));
    let samples = sample_pattern(1_600);
    let pcm = fake.write_pcm("fallback-tone.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
    ]);

    let (handle, rx) = spawn_capture(InputSource::Microphone { device: None })
        .expect("fallback to parecord when pw-record missing");
    assert_eq!(expect_chunk(&rx, Duration::from_secs(3)).len(), 1600);
    let argv = fake.read_recorded_argv("parecord");
    assert!(argv.contains(&"--device=@DEFAULT_SOURCE@".to_owned()));
    assert!(argv.contains(&"--format=s16le".to_owned()));
    assert!(!fake.argv_file("pw-record").exists());
    handle.stop();
}

#[test]
fn stop_kills_reaps_and_joins_without_hanging_even_with_stderr_flood() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("stop-flood");
    fake.add_pw_record();
    fake.write_state("info", &pipewire_info("mic0"));
    let samples = sample_pattern(1_600);
    let pcm = fake.write_pcm("loop-tone.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
        ("FAKE_STDERR_FLOOD", OsStr::new("1")),
    ]);

    let (handle, rx) = spawn_capture(InputSource::Microphone { device: None })
        .expect("spawn noisy streaming capture");
    assert_eq!(expect_chunk(&rx, Duration::from_secs(3)).len(), 1600);

    let pid_path = fake.pid_file("pw-record");
    wait_for_file(&pid_path, Duration::from_secs(2));
    let pid = read_pid_file(&pid_path);
    assert!(PathBuf::from(format!("/proc/{pid}")).exists());

    let start = Instant::now();
    handle.stop();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "stop must return promptly, took {elapsed:?}"
    );
    assert_reaped(pid);
    assert_receiver_disconnects(&rx);

    // Dropping the handle without calling stop also kills and reaps.
    let (handle2, rx2) = spawn_capture(InputSource::Microphone { device: None })
        .expect("spawn second streaming capture");
    assert_eq!(expect_chunk(&rx2, Duration::from_secs(3)).len(), 1600);
    wait_for_file(&pid_path, Duration::from_secs(2));
    // Re-read pid file: second process overwrites it (different pid).
    let deadline = Instant::now() + Duration::from_secs(2);
    let pid2 = loop {
        let candidate = read_pid_file(&pid_path);
        if candidate != pid {
            break candidate;
        }
        assert!(
            Instant::now() < deadline,
            "second capture pid was not written"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(PathBuf::from(format!("/proc/{pid2}")).exists());
    drop(handle2);
    assert_reaped(pid2);
}

#[test]
fn child_exit_after_start_emits_source_lost_and_reaps_without_reconnecting() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("source-lost");
    fake.add_pw_record();
    fake.write_state("info", &pipewire_info("mic0"));
    let samples = sample_pattern(1_600);
    let pcm = fake.write_pcm("final-chunk.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
        ("FAKE_REC_MODE", OsStr::new("once_exit")),
        ("FAKE_EXIT_CODE", OsStr::new("1")),
        (
            "FAKE_STDERR_TEXT",
            OsStr::new("fake usb microphone unplugged\r\n"),
        ),
    ]);

    let (handle, rx) = spawn_capture(InputSource::Microphone {
        device: Some("usb-mic-name".to_owned()),
    })
    .expect("spawn capture whose source exits after first chunk");

    let first = recv_event(&rx, Duration::from_secs(3));
    let chunk = match first {
        AudioEvent::Chunk(c) => c,
        other => panic!("expected initial Chunk before SourceLost, got {other:?}"),
    };
    assert_amplitudes(&chunk, &samples);

    match recv_event(&rx, Duration::from_secs(3)) {
        AudioEvent::SourceLost(message) => {
            assert!(!message.trim().is_empty());
            assert_no_control_chars(&message);
        }
        other => panic!("expected SourceLost on child exit, got {other:?}"),
    }

    // No silent reconnect/restart and no duplicate terminal event: nothing else
    // may arrive after SourceLost (channel only drains or disconnects).
    match rx.recv_timeout(Duration::from_millis(250)) {
        Ok(event) => panic!("unexpected event after SourceLost: {event:?}"),
        Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
    }

    let pid = read_pid_file(&fake.pid_file("pw-record"));
    assert_reaped(pid);
    handle.stop();
    assert_reaped(pid);
}

#[test]
fn missing_capture_binaries_return_unavailable() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("missing-binaries");
    // Case 1: completely empty PATH (no pactl, pw-record, or parecord).
    {
        let _env = fake_env(&fake);
        match spawn_capture(InputSource::Microphone { device: None }) {
            Err(err @ AudioError::Unavailable(_)) => assert_no_control_chars(&err.to_string()),
            other => panic!("expected Unavailable with empty PATH, got {other:?}"),
        }
    }

    // Case 2: pactl reports PipeWire, but neither pw-record nor parecord exists.
    fake.write_state("info", &pipewire_info("mic0"));
    let _env = fake_env(&fake);
    match spawn_capture(InputSource::Microphone { device: None }) {
        Err(err @ AudioError::Unavailable(_)) => assert_no_control_chars(&err.to_string()),
        other => panic!("expected Unavailable when pw-record/parecord missing, got {other:?}"),
    }
}

#[test]
fn system_output_returns_not_implemented_in_phase2() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("not-implemented");
    let _env = fake_env(&fake);

    match spawn_capture(InputSource::SystemOutput { sink: None }) {
        Err(AudioError::NotImplemented(_)) => {}
        other => panic!("expected NotImplemented for default SystemOutput, got {other:?}"),
    }
    match spawn_capture(InputSource::SystemOutput {
        sink: Some("alsa_output.pci.analog-stereo".to_owned()),
    }) {
        Err(AudioError::NotImplemented(_)) => {}
        other => panic!("expected NotImplemented for named SystemOutput, got {other:?}"),
    }
}

fn drain_until_disconnect(rx: &Receiver<AudioEvent>) -> Vec<AudioEvent> {
    let mut events = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(event) => events.push(event),
            Err(RecvTimeoutError::Disconnected) => return events,
            Err(RecvTimeoutError::Timeout) => panic!(
                "capture channel did not disconnect; stalled after {} events",
                events.len()
            ),
        }
    }
}

fn run_stalled_consumer_regression(chunk_count: usize, tag: &str) {
    let _lock = lock_tests();
    let fake = FakeAudio::new(tag);
    fake.add_pw_record();
    fake.write_state("info", &pipewire_info("mic0"));

    // Exact payload of `chunk_count` 100 ms chunks with distinct values per chunk.
    let samples = sample_pattern(chunk_count * 1_600);
    let pcm = fake.write_pcm("burst.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
        ("FAKE_REC_MODE", OsStr::new("once_exit")),
        ("FAKE_EXIT_CODE", OsStr::new("0")),
    ]);

    let (handle, rx) = spawn_capture(InputSource::Microphone { device: None })
        .expect("spawn burst capture that exits after writing");

    // Let the 64-slot channel fill and the child finish/close, while consumer
    // holds rx without reading past the old 500 ms terminal-send cap and 200 ms drain cap.
    std::thread::sleep(Duration::from_millis(1_100));

    let events = drain_until_disconnect(&rx);
    assert_eq!(
        events.len(),
        chunk_count + 1,
        "expected {chunk_count} chunks followed by one SourceLost, got {} events",
        events.len()
    );
    for (idx, event) in events[..chunk_count].iter().enumerate() {
        match event {
            AudioEvent::Chunk(chunk) => {
                assert_amplitudes(chunk, &samples[idx * 1_600..(idx + 1) * 1_600])
            }
            other => panic!("event {idx}: expected Chunk, got {other:?}"),
        }
    }
    match &events[chunk_count] {
        AudioEvent::SourceLost(message) => {
            assert!(!message.trim().is_empty());
            assert_no_control_chars(message);
        }
        other => panic!("final event must be SourceLost after all chunks, got {other:?}"),
    }

    let pid = read_pid_file(&fake.pid_file("pw-record"));
    assert_reaped(pid);
    handle.stop();
}

#[test]
fn terminal_event_not_dropped_when_channel_full_and_consumer_stalled() {
    // Exactly 64 chunks fill the 64-slot channel with zero tail left in the pipe:
    // reader finishes and exits, leaving SourceLost to be sent into a full channel.
    run_stalled_consumer_regression(64, "stall-exact-cap");
}

#[test]
fn burst_tail_chunks_not_dropped_when_consumer_stalls_past_drain_window() {
    // 80 chunks exceed the 64-slot channel: the tail must not be discarded under
    // consumer backpressure, and SourceLost must follow every chunk in order.
    run_stalled_consumer_regression(80, "stall-burst-tail");
}

#[test]
fn stop_and_drop_return_promptly_with_full_channel_and_non_reading_consumer() {
    let _lock = lock_tests();
    let fake = FakeAudio::new("full-channel-stop");
    fake.add_pw_record();
    fake.write_state("info", &pipewire_info("mic0"));
    let samples = sample_pattern(1_600);
    let pcm = fake.write_pcm("loop.s16le", &samples);
    let _env = EnvGuard::set(&[
        ("PATH", fake.bin_path()),
        ("FAKE_STATE_DIR", fake.state_dir.as_os_str()),
        ("FAKE_PCM_FILE", pcm.as_os_str()),
    ]);

    // Intentional stop while channel is full and consumer is not reading.
    let (handle, rx) = spawn_capture(InputSource::Microphone { device: None })
        .expect("spawn continuous capture for stop test");
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !rx.is_empty(),
        "channel should contain buffered chunks before stop"
    );
    let start = Instant::now();
    handle.stop();
    let stop_elapsed = start.elapsed();
    assert!(
        stop_elapsed < Duration::from_secs(1),
        "stop must stay prompt under full-channel backpressure, took {stop_elapsed:?}"
    );
    let pid = read_pid_file(&fake.pid_file("pw-record"));
    assert_reaped(pid);
    assert_receiver_disconnects(&rx);
    drop(rx);

    // Drop (without stop) while consumer still holds rx open and unread.
    let (handle2, rx2) = spawn_capture(InputSource::Microphone { device: None })
        .expect("spawn continuous capture for drop test");
    let deadline = Instant::now() + Duration::from_secs(2);
    while rx2.len() < 64 {
        assert!(
            Instant::now() < deadline,
            "channel did not fill to capacity before drop (len={})",
            rx2.len()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid_path = fake.pid_file("pw-record");
    let pid2 = {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let candidate = read_pid_file(&pid_path);
            if candidate != pid {
                break candidate;
            }
            assert!(Instant::now() < deadline, "second capture pid not written");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let start = Instant::now();
    drop(handle2);
    let drop_elapsed = start.elapsed();
    assert!(
        drop_elapsed < Duration::from_secs(1),
        "drop must stay prompt under full-channel backpressure, took {drop_elapsed:?}"
    );
    assert_reaped(pid2);
    drop(rx2);
}
