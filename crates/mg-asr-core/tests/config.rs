//! Integration tests for XDG config schema, paths, atomic saves, and model paths.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use mg_asr_core::paths::{self, model_dir_candidates, model_dir_candidates_from};
use mg_asr_core::{
    CONFIG_VERSION, Config, ConfigError, DeliveryConfig, EngineSettings, GeneralConfig,
    InputConfig, InputKind, InputSource, Language, PostprocSettings, ProviderConfig,
    ShortcutConfig, config_path, ensure_state_dir, load_config, load_config_from,
    load_config_with_warnings, parse_config_str, resolve_threads_for, save_config,
    save_config_atomic, state_dir,
};

static TEST_LOCK: Mutex<()> = Mutex::new(());
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn lock_tests() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        for _ in 0..1024 {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "mg-asr-config-test-{}-{id}-{tag}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create temp dir {}: {err}", path.display()),
            }
        }
        panic!("failed to allocate a unique temp dir");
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

/// Restores previous environment values on drop.
///
/// Declared after `lock_tests()` and `TempDir` so environment variables are
/// restored before the temp dir is removed and before the lock is released.
struct EnvGuard {
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn apply(pairs: &[(&'static str, Option<&OsStr>)]) -> Self {
        let mut previous = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            previous.push((*key, std::env::var_os(key)));
            // SAFETY: caller holds `TEST_LOCK` for the entire lifetime of this
            // guard, and no other thread in this binary reads or writes these
            // variables without holding `TEST_LOCK`.
            unsafe {
                match value {
                    Some(val) => std::env::set_var(key, val),
                    None => std::env::remove_var(key),
                }
            }
        }
        Self { previous }
    }

    fn set(pairs: &[(&'static str, &OsStr)]) -> Self {
        let owned: Vec<(&'static str, Option<&OsStr>)> =
            pairs.iter().map(|(k, v)| (*k, Some(*v))).collect();
        Self::apply(&owned)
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

fn isolated_env<'a>(
    xdg_config: Option<&'a Path>,
    xdg_state: Option<&'a Path>,
    home: &'a Path,
) -> EnvGuard {
    EnvGuard::apply(&[
        ("XDG_CONFIG_HOME", xdg_config.map(Path::as_os_str)),
        ("XDG_STATE_HOME", xdg_state.map(Path::as_os_str)),
        ("HOME", Some(home.as_os_str())),
        ("MG_ASR_MODEL_DIR", None),
        ("XDG_DATA_HOME", None),
    ])
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

struct ModeRestore {
    path: PathBuf,
    mode: u32,
}

impl Drop for ModeRestore {
    fn drop(&mut self) {
        #[cfg(unix)]
        set_mode(&self.path, self.mode);
    }
}

fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn assert_no_temp_files(dir: &Path) {
    for name in dir_entries(dir) {
        assert!(
            !name.ends_with(".tmp")
                && !name.contains(".tmp-")
                && !name.starts_with(".mg-asr-config"),
            "unexpected leftover temporary file {name} in {}",
            dir.display()
        );
    }
}

#[test]
fn missing_file_returns_defaults() {
    let _lock = lock_tests();
    let tmp = TempDir::new("missing");
    let _env = isolated_env(
        Some(&tmp.path().join("xdg-config")),
        Some(&tmp.path().join("xdg-state")),
        tmp.path(),
    );

    let loaded = load_config().expect("missing config returns defaults");
    assert_eq!(loaded, Config::default());
    assert_eq!(loaded.version, 1);

    let explicit_missing = tmp.path().join("does-not-exist.toml");
    let (cfg, warnings) = load_config_from(&explicit_missing).expect("explicit missing path");
    assert_eq!(cfg, Config::default());
    assert!(warnings.is_empty());

    // A file with some fields omitted fills missing fields from defaults.
    let partial_path = tmp.path().join("partial.toml");
    fs::write(&partial_path, "[general]\nlanguage = \"fa\"\n").unwrap();
    let (partial, warnings) = load_config_from(&partial_path).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(partial.version, 1);
    assert_eq!(partial.general.language, Language::Fa);
    assert!(!partial.general.push_to_talk);
    assert_eq!(partial.engine, EngineSettings::default());
    assert_eq!(partial.postproc, PostprocSettings::default());
    assert_eq!(partial.delivery, DeliveryConfig::default());
    assert_eq!(partial.input, InputConfig::default());
    assert_eq!(partial.shortcuts, ShortcutConfig::default());
    assert!(partial.providers.is_empty());
}

#[test]
fn default_roundtrip_equals_input() {
    let tmp = TempDir::new("roundtrip-default");
    let config = Config::default();

    // Direct TOML string roundtrip.
    let serialized = toml::to_string_pretty(&config).expect("serialize default config");
    let (parsed, warnings) = parse_config_str(&serialized).expect("parse serialized config");
    assert!(warnings.is_empty());
    assert_eq!(parsed, config);

    // File roundtrip via atomic store and load_config_from.
    let path = tmp.path().join("config.toml");
    save_config_atomic(&path, &config).expect("atomic save default config");
    let (from_file, warnings) = load_config_from(&path).expect("load saved config");
    assert!(warnings.is_empty());
    assert_eq!(from_file, config);
    assert_no_temp_files(tmp.path());
}

#[test]
fn non_default_roundtrip_equals_input() {
    let tmp = TempDir::new("roundtrip-custom");
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        "openai".to_string(),
        ProviderConfig {
            base_url: Some("https://api.example.invalid/v1".to_string()),
            model: Some("example-model".to_string()),
        },
    );
    let config = Config {
        version: CONFIG_VERSION,
        general: GeneralConfig {
            language: Language::Fa,
            push_to_talk: true,
        },
        engine: EngineSettings {
            threads: Some(3),
            beam: 8,
            low_cpu: true,
        },
        postproc: PostprocSettings {
            enabled: false,
            normalize: false,
            english_punctuation: false,
            persian_punctuation: true,
        },
        delivery: DeliveryConfig { auto_paste: true },
        input: InputConfig {
            active: InputKind::SystemOutput,
            microphone: Some("alsa_input.usb-headset".to_string()),
            system_output: Some("alsa_output.speakers.monitor".to_string()),
        },
        shortcuts: ShortcutConfig {
            toggle: "Super+D".to_string(),
            english: "Ctrl+Shift+E".to_string(),
            persian: "Ctrl+Shift+P".to_string(),
        },
        providers,
    };

    let serialized = toml::to_string(&config).unwrap();
    let (parsed, warnings) = parse_config_str(&serialized).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(parsed, config);

    let path = tmp.path().join("config.toml");
    save_config_atomic(&path, &config).unwrap();
    let (from_file, warnings) = load_config_from(&path).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(from_file, config);
}

#[cfg(unix)]
#[test]
fn state_dir_is_created_with_mode_0700() {
    let _lock = lock_tests();
    let tmp = TempDir::new("state-mode");
    let xdg_state = tmp.path().join("xdg-state");
    fs::create_dir(&xdg_state).unwrap();
    set_mode(&xdg_state, 0o755);
    let root_mode_before = mode_of(tmp.path());
    let _env = isolated_env(None, Some(&xdg_state), tmp.path());

    let dir = state_dir();
    assert_eq!(dir, xdg_state.join("mg-asr"));
    assert!(dir.is_dir());
    assert_eq!(mode_of(&dir), 0o700);
    // Unrelated parent directories must not be chmodded.
    assert_eq!(mode_of(&xdg_state), 0o755);
    assert_eq!(mode_of(tmp.path()), root_mode_before);

    // Existing loose permissions on the mg-asr state dir itself are tightened.
    set_mode(&dir, 0o755);
    let again = state_dir();
    assert_eq!(again, dir);
    assert_eq!(mode_of(&dir), 0o700);

    let ensured = ensure_state_dir().unwrap();
    assert_eq!(ensured, dir);
    assert_eq!(mode_of(&ensured), 0o700);

    // HOME fallback when XDG_STATE_HOME is unset.
    let _home_only = EnvGuard::apply(&[("XDG_STATE_HOME", None)]);
    let fallback = state_dir();
    assert_eq!(fallback, tmp.path().join(".local/state/mg-asr"));
    assert!(fallback.is_dir());
    assert_eq!(mode_of(&fallback), 0o700);
}

#[test]
fn unknown_key_warns_without_failing() {
    let tmp = TempDir::new("unknown-keys");
    let path = tmp.path().join("config.toml");
    fs::write(
        &path,
        r#"
version = 1
unknown_root_key = 42

[general]
language = "fa"
extra_general_flag = true

[shortcuts]
toggle = "Ctrl+Alt+Z"
mystery_shortcut = "nope"

[providers.custom]
base_url = "https://example.invalid/v1"
key = "super-secret-value-that-must-never-be-echoed"
"#,
    )
    .unwrap();

    let (config, warnings) = load_config_from(&path).expect("unknown keys do not fail load");
    assert_eq!(config.general.language, Language::Fa);
    assert_eq!(config.shortcuts.toggle, "Ctrl+Alt+Z");
    assert_eq!(
        config
            .providers
            .get("custom")
            .and_then(|p| p.base_url.as_deref()),
        Some("https://example.invalid/v1")
    );
    assert!(!warnings.is_empty(), "expected unknown key warnings");
    let joined = warnings.join("\n");
    for expected_path in [
        "unknown_root_key",
        "general.extra_general_flag",
        "shortcuts.mystery_shortcut",
        "providers.custom.key",
    ] {
        assert!(
            joined.contains(expected_path),
            "warnings should mention {expected_path}: {joined}"
        );
    }
    assert!(
        !joined.contains("super-secret-value-that-must-never-be-echoed"),
        "warnings must not include unknown field values: {joined}"
    );

    // Saving the loaded config drops unknown keys; reloading produces no warnings.
    let saved_path = tmp.path().join("saved.toml");
    save_config_atomic(&saved_path, &config).unwrap();
    let saved_text = fs::read_to_string(&saved_path).unwrap();
    for dropped in ["unknown_root_key", "extra_general_flag", "mystery_shortcut"] {
        assert!(
            !saved_text.contains(dropped),
            "{dropped} still present in saved config"
        );
    }
    let (reloaded, reload_warnings) = load_config_from(&saved_path).unwrap();
    assert!(
        reload_warnings.is_empty(),
        "warnings after save: {reload_warnings:?}"
    );
    assert_eq!(reloaded, config);
    assert_no_temp_files(tmp.path());
}

#[test]
fn invalid_language_error_names_field() {
    for bad_toml in [
        "version = 1\n[general]\nlanguage = \"de\"\n",
        "version = 1\n[general]\nlanguage = 5\n",
        "version = 1\n[general]\nlanguage = [\"en\"]\n",
    ] {
        let err = parse_config_str(bad_toml).expect_err("invalid language must fail");
        assert!(
            err.to_string().contains("general.language"),
            "error message should name general.language: {err}"
        );
    }

    let tmp = TempDir::new("bad-lang-file");
    let path = tmp.path().join("config.toml");
    fs::write(&path, "[general]\nlanguage = \"xx\"\n").unwrap();
    let err = load_config_from(&path).expect_err("invalid language in file fails");
    assert!(err.to_string().contains("general.language"), "got: {err}");
    assert_no_temp_files(tmp.path());
}

#[test]
fn default_config_has_no_secret_fields() {
    fn check_table(table: &toml::value::Table) {
        for (key, value) in table {
            let lower = key.to_ascii_lowercase();
            for banned in ["key", "token", "secret", "api"] {
                assert!(
                    !lower.contains(banned),
                    "config key {key} contains forbidden fragment {banned}"
                );
            }
            if let toml::Value::Table(inner) = value {
                check_table(inner);
            }
        }
    }

    let config = Config::default();
    for text in [
        toml::to_string(&config).unwrap(),
        toml::to_string_pretty(&config).unwrap(),
    ] {
        let value: toml::Value = toml::from_str(&text).unwrap();
        check_table(value.as_table().unwrap());
    }

    // Provider placeholder fields must also be non-secret.
    let mut with_provider = Config::default();
    with_provider.providers.insert(
        "custom".to_string(),
        ProviderConfig {
            base_url: Some("https://example.invalid".to_string()),
            model: Some("m".to_string()),
        },
    );
    let text = toml::to_string(&with_provider).unwrap();
    let value: toml::Value = toml::from_str(&text).unwrap();
    check_table(value.as_table().unwrap());
}

#[cfg(unix)]
#[test]
fn atomic_save_leaves_old_file_intact_on_write_failure() {
    let tmp = TempDir::new("write-fail");
    let dir = tmp.path().join("config-dir");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("config.toml");
    let original = b"version = 1\n# original bytes\n";
    fs::write(&path, original).unwrap();

    let entries_before = dir_entries(&dir);
    set_mode(&dir, 0o555);
    let _restore = ModeRestore {
        path: dir.clone(),
        mode: 0o755,
    };

    let mut updated = Config::default();
    updated.general.language = Language::Fa;
    let result = save_config_atomic(&path, &updated);
    assert!(result.is_err(), "save into read-only dir must fail");
    let message = result.unwrap_err().to_string();
    assert!(!message.is_empty(), "error message should be non-empty");

    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(dir_entries(&dir), entries_before);
}

#[test]
fn atomic_save_leaves_target_intact_and_no_temp_leftovers_on_rename_failure() {
    let tmp = TempDir::new("rename-fail");
    // Destination is an existing non-empty directory, so file -> dir rename fails
    // after the temporary file has been written and flushed.
    let target = tmp.path().join("config.toml");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("keep.txt"), b"keep me").unwrap();

    let entries_before = dir_entries(tmp.path());
    let err = save_config_atomic(&target, &Config::default())
        .expect_err("renaming a file over a non-empty directory must fail");
    assert!(!err.to_string().is_empty());

    assert!(target.is_dir());
    assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep me");
    assert_eq!(dir_entries(tmp.path()), entries_before);
    assert_no_temp_files(tmp.path());
}

#[test]
fn atomic_save_missing_or_invalid_parent_dir_errors_clearly() {
    let tmp = TempDir::new("missing-parent");
    let missing_dir = tmp.path().join("does-not-exist");
    let target = missing_dir.join("config.toml");
    let err = save_config_atomic(&target, &Config::default())
        .expect_err("missing destination directory must produce a clear error");
    let message = err.to_string();
    assert!(
        message.contains("does-not-exist"),
        "error should mention the problematic directory: {message}"
    );
    assert!(
        !missing_dir.exists(),
        "save_config_atomic must not silently create a missing parent dir"
    );

    let file_as_dir = tmp.path().join("regular-file");
    fs::write(&file_as_dir, b"not a dir").unwrap();
    let target2 = file_as_dir.join("config.toml");
    let err2 = save_config_atomic(&target2, &Config::default())
        .expect_err("file parent component must produce a clear error");
    assert!(err2.to_string().contains("regular-file"), "got: {err2}");
    assert_eq!(dir_entries(tmp.path()), vec!["regular-file".to_string()]);
}

#[test]
fn config_path_and_state_dir_respect_xdg_and_home_fallbacks() {
    let _lock = lock_tests();
    let tmp = TempDir::new("xdg-paths");
    let xdg_config = tmp.path().join("xdg-config");
    let xdg_state = tmp.path().join("xdg-state");

    assert_eq!(
        paths::config_path_from(Some(Path::new("/cfg")), Some(Path::new("/home/u"))),
        PathBuf::from("/cfg/mg-asr/config.toml")
    );
    assert_eq!(
        paths::config_path_from(None, Some(Path::new("/home/u"))),
        PathBuf::from("/home/u/.config/mg-asr/config.toml")
    );
    assert_eq!(
        paths::state_dir_from(Some(Path::new("/state")), Some(Path::new("/home/u"))),
        PathBuf::from("/state/mg-asr")
    );
    assert_eq!(
        paths::state_dir_from(None, Some(Path::new("/home/u"))),
        PathBuf::from("/home/u/.local/state/mg-asr")
    );

    let _env = isolated_env(Some(&xdg_config), Some(&xdg_state), tmp.path());
    assert_eq!(config_path(), xdg_config.join("mg-asr/config.toml"));
    assert_eq!(state_dir(), xdg_state.join("mg-asr"));

    // Empty XDG variables fall back to HOME.
    let _empty = EnvGuard::set(&[
        ("XDG_CONFIG_HOME", OsStr::new("")),
        ("XDG_STATE_HOME", OsStr::new("")),
    ]);
    assert_eq!(config_path(), tmp.path().join(".config/mg-asr/config.toml"));
    assert_eq!(state_dir(), tmp.path().join(".local/state/mg-asr"));
}

#[test]
fn version_mismatch_fails_with_expected_and_actual() {
    for actual in [0u32, 2, 7, 99] {
        let text = format!("version = {actual}\n");
        let err = parse_config_str(&text).expect_err("unsupported version must fail");
        let message = err.to_string();
        assert!(
            message.contains(&actual.to_string()) && message.contains(&CONFIG_VERSION.to_string()),
            "version mismatch message must name expected and actual versions: {message}"
        );
    }

    let err = parse_config_str("version = \"one\"\n").expect_err("non-integer version fails");
    assert!(err.to_string().contains("version"), "got: {err}");

    // Missing version defaults to 1.
    let (cfg, warnings) = parse_config_str("").unwrap();
    assert!(warnings.is_empty());
    assert_eq!(cfg, Config::default());

    let err: ConfigError = parse_config_str("version = 2\n").unwrap_err();
    assert!(matches!(
        err,
        ConfigError::UnsupportedVersion {
            expected: 1,
            actual: 2
        }
    ));
}

#[test]
fn input_active_source_roundtrips_all_four_cases() {
    let cases = [
        (
            InputSource::Microphone { device: None },
            InputKind::Microphone,
        ),
        (
            InputSource::Microphone {
                device: Some("usb-mic".to_owned()),
            },
            InputKind::Microphone,
        ),
        (
            InputSource::SystemOutput { sink: None },
            InputKind::SystemOutput,
        ),
        (
            InputSource::SystemOutput {
                sink: Some("speakers.monitor".to_owned()),
            },
            InputKind::SystemOutput,
        ),
    ];

    for (source, expected_active) in cases {
        let mut input = InputConfig::default();
        input.update_from_source(&source);
        assert_eq!(input.active, expected_active);
        assert_eq!(input.to_source(), source);
        assert_eq!(InputSource::from(&input), source);

        let config = Config {
            input,
            ..Config::default()
        };
        let serialized = toml::to_string_pretty(&config).unwrap();
        let (parsed, warnings) = parse_config_str(&serialized).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(parsed.input, config.input);
        assert_eq!(parsed.input.to_source(), source);
    }

    // Explicit `[input] active` parsing covers specific devices directly.
    let (parsed, warnings) =
        parse_config_str("[input]\nactive = \"system_output\"\nsystem_output = \"sink.monitor\"\n")
            .expect("explicit active config");
    assert!(warnings.is_empty());
    assert_eq!(
        parsed.input.to_source(),
        InputSource::SystemOutput {
            sink: Some("sink.monitor".to_owned())
        }
    );
    let (parsed, warnings) =
        parse_config_str("[input]\nactive = \"microphone\"\nmicrophone = \"mic-a\"\n")
            .expect("explicit microphone config");
    assert!(warnings.is_empty());
    assert_eq!(
        parsed.input.to_source(),
        InputSource::Microphone {
            device: Some("mic-a".to_owned())
        }
    );

    // Legacy configs without `active` and with only `system_output` infer system output.
    let (legacy, warnings) =
        parse_config_str("[input]\nsystem_output = \"old-sink\"\n").expect("legacy input config");
    assert!(warnings.is_empty());
    assert_eq!(legacy.input.active, InputKind::SystemOutput);
    assert_eq!(
        legacy.input.to_source(),
        InputSource::SystemOutput {
            sink: Some("old-sink".to_owned())
        }
    );
}

#[test]
fn threads_none_resolves_to_clamped_physical_cores() {
    let config = Config::default();
    assert_eq!(config.engine.threads, None);
    let resolved = config.resolve_threads();
    assert!(
        (2..=4).contains(&resolved),
        "resolved threads {resolved} not in 2..=4"
    );
    assert_eq!(config.effective_threads(), resolved);
    assert!((2..=4).contains(&resolve_threads_for(None)));
    assert_eq!(resolve_threads_for(Some(1)), 1);
    assert_eq!(resolve_threads_for(Some(8)), 8);

    let mut custom = config;
    custom.engine.threads = Some(6);
    assert_eq!(custom.resolve_threads(), 6);
}

#[test]
fn input_shortcut_and_postproc_defaults_match_spec() {
    let config = Config::default();
    assert_eq!(config.version, 1);
    assert_eq!(config.general.language, Language::En);
    assert!(!config.general.push_to_talk);
    assert_eq!(config.engine.threads, None);
    assert_eq!(config.engine.beam, 4);
    assert!(!config.engine.low_cpu);
    assert!(config.postproc.enabled);
    assert!(config.postproc.normalize);
    assert!(config.postproc.english_punctuation);
    assert!(!config.postproc.persian_punctuation);
    assert!(!config.delivery.auto_paste);
    assert_eq!(config.input.active, InputKind::Microphone);
    assert_eq!(config.input.microphone, None);
    assert_eq!(config.input.system_output, None);
    assert_eq!(
        config.input.to_source(),
        InputSource::Microphone { device: None }
    );
    assert_eq!(config.shortcuts.toggle, "Ctrl+Alt+Space");
    assert_eq!(config.shortcuts.english, "Ctrl+Alt+E");
    assert_eq!(config.shortcuts.persian, "Ctrl+Alt+P");
    assert!(config.providers.is_empty());
}

#[test]
fn invalid_field_types_name_their_field() {
    let cases = [
        ("[engine]\nbeam = \"wide\"\n", "engine.beam"),
        ("[engine]\nthreads = -3\n", "engine.threads"),
        ("[engine]\nthreads = 70000\n", "engine.threads"),
        ("[delivery]\nauto_paste = \"yes\"\n", "delivery.auto_paste"),
        ("[input]\nmicrophone = 42\n", "input.microphone"),
        ("[input]\nsystem_output = false\n", "input.system_output"),
        ("[input]\nactive = \"speaker\"\n", "input.active"),
        ("[shortcuts]\npersian = 9\n", "shortcuts.persian"),
        ("[shortcuts]\ntoggle = []\n", "shortcuts.toggle"),
        ("[postproc]\nenabled = \"true\"\n", "postproc.enabled"),
        ("[general]\npush_to_talk = \"no\"\n", "general.push_to_talk"),
        ("general = \"oops\"\n", "general"),
        (
            "[providers.custom]\nbase_url = 12\n",
            "providers.custom.base_url",
        ),
    ];
    for (toml_text, field) in cases {
        let err = parse_config_str(toml_text).expect_err("invalid field type must fail");
        assert!(
            err.to_string().contains(field),
            "expected error naming {field}, got: {err}"
        );
    }
}

#[test]
fn load_config_emits_warnings_to_stderr_and_not_stdout() {
    let _lock = lock_tests();
    let tmp = TempDir::new("stderr-warn");
    let xdg_config = tmp.path().join("xdg-config");
    let mg_dir = xdg_config.join("mg-asr");
    fs::create_dir_all(&mg_dir).unwrap();
    fs::write(
        mg_dir.join("config.toml"),
        "version = 1\nbogus_warning_key = 123\n",
    )
    .unwrap();

    // Spawn a child instance of this test binary so OS-level fd 1/fd 2 are real
    // pipes (libtest's per-thread output capture in-process would intercept eprintln!).
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "load_config_emits_warnings_child_helper",
            "--nocapture",
        ])
        .env("MG_ASR_TEST_WARN_CHILD", "1")
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_STATE_HOME", tmp.path().join("xdg-state"))
        .env("HOME", tmp.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("spawn child test process");

    assert!(
        child.status.success(),
        "child failed: status={} stderr={}",
        child.status,
        String::from_utf8_lossy(&child.stderr)
    );
    let stderr_text = String::from_utf8_lossy(&child.stderr);
    let stdout_text = String::from_utf8_lossy(&child.stdout);
    assert!(
        stderr_text.contains("mg-asr config warning") && stderr_text.contains("bogus_warning_key"),
        "stderr should carry warning, got: {stderr_text}"
    );
    assert!(
        !stderr_text.contains("123"),
        "warning must not echo unknown value: {stderr_text}"
    );
    assert!(
        !stdout_text.contains("bogus_warning_key") && !stdout_text.contains("config warning"),
        "stdout must not carry warnings: {stdout_text}"
    );
}

#[test]
fn load_config_emits_warnings_child_helper() {
    if std::env::var_os("MG_ASR_TEST_WARN_CHILD").is_none() {
        return;
    }
    let loaded = load_config().expect("load_config succeeds with unknown key");
    assert_eq!(loaded, Config::default());
    // Non-printing variants return warnings to caller without emitting to stderr.
    let (_cfg, warnings) = load_config_from(&config_path()).unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(load_config_with_warnings().unwrap().1.len(), 1);
}

#[test]
fn model_resolver_order_is_unchanged() {
    let _lock = lock_tests();
    assert_eq!(
        model_dir_candidates_from(
            Some(Path::new("/custom/models")),
            Some(Path::new("/xdg/data")),
            Some(Path::new("/home/u")),
        ),
        vec![
            PathBuf::from("/custom/models"),
            PathBuf::from("/xdg/data/mg-asr/models"),
            PathBuf::from("/usr/share/mg-asr/models"),
            PathBuf::from("/usr/local/share/tinyasr/models"),
        ]
    );

    let _env = EnvGuard::set(&[
        ("MG_ASR_MODEL_DIR", OsStr::new("/override/models")),
        ("XDG_DATA_HOME", OsStr::new("/xdg/data")),
        ("HOME", OsStr::new("/home/u")),
    ]);
    assert_eq!(
        model_dir_candidates(),
        vec![
            PathBuf::from("/override/models"),
            PathBuf::from("/xdg/data/mg-asr/models"),
            PathBuf::from("/usr/share/mg-asr/models"),
            PathBuf::from("/usr/local/share/tinyasr/models"),
        ]
    );

    let _fallback = EnvGuard::apply(&[("MG_ASR_MODEL_DIR", None), ("XDG_DATA_HOME", None)]);
    assert_eq!(
        model_dir_candidates(),
        vec![
            PathBuf::from("/home/u/.local/share/mg-asr/models"),
            PathBuf::from("/usr/share/mg-asr/models"),
            PathBuf::from("/usr/local/share/tinyasr/models"),
        ]
    );
}

#[cfg(unix)]
#[test]
fn save_config_creates_xdg_dir_and_load_config_reads_it_back() {
    let _lock = lock_tests();
    let tmp = TempDir::new("save-xdg");
    let xdg_config = tmp.path().join("xdg-config");
    let _env = isolated_env(Some(&xdg_config), None, tmp.path());

    let mut config = Config::default();
    config.general.language = Language::Fa;
    config.general.push_to_talk = true;
    config.delivery.auto_paste = true;

    save_config(&config).expect("save_config creates XDG config dir");
    let path = config_path();
    assert!(path.is_file());
    // Config is non-secret, but must never be group/world writable.
    assert_eq!(mode_of(&path) & 0o022, 0);

    let loaded = load_config().expect("load_config reads saved file");
    assert_eq!(loaded, config);

    // Saving over an existing file atomically replaces it.
    let mut second = config.clone();
    second.general.language = Language::En;
    save_config(&second).unwrap();
    assert_eq!(load_config().unwrap(), second);
    assert_no_temp_files(path.parent().unwrap());
}
