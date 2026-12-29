//! XDG TOML configuration schema, loading, and atomic saving.
//!
//! Config is non-secret: API keys and other credentials never appear in `Config`
//! or in TOML files. They belong exclusively to Secret Service via `oo7`
//! (service `mg-asr`, account `provider:<name>`). Transcript text is also never
//! stored here.
//!
//! Unknown TOML keys are tolerated on load with a warning (key path only, never
//! values) and dropped on the next save. Missing keys take schema defaults.
//! Saving serializes fully in memory first, then writes a `create_new` temporary
//! file in the destination directory, flushes/syncs it, and renames it atomically.

use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::{EngineSettings, InputKind, InputSource, Language, PostprocSettings};

pub use crate::paths::{
    config_path, config_path_from, ensure_state_dir, state_dir, state_dir_from,
};

/// Supported `mg-asr` config schema version.
pub const CONFIG_VERSION: u32 = 1;

/// Minimum thread count chosen by `threads = None` auto resolution.
pub const MIN_AUTO_THREADS: u16 = 2;

/// Maximum thread count chosen by `threads = None` auto resolution.
pub const MAX_AUTO_THREADS: u16 = 4;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

type Table = toml::value::Table;

const ROOT_KEYS: &[&str] = &[
    "version",
    "general",
    "engine",
    "postproc",
    "delivery",
    "input",
    "shortcuts",
    "providers",
];
const GENERAL_KEYS: &[&str] = &["language", "push_to_talk"];
const ENGINE_KEYS: &[&str] = &["threads", "beam", "low_cpu"];
const POSTPROC_KEYS: &[&str] = &[
    "enabled",
    "normalize",
    "english_punctuation",
    "persian_punctuation",
];
const DELIVERY_KEYS: &[&str] = &["auto_paste"];
const INPUT_KEYS: &[&str] = &["active", "microphone", "system_output"];
const SHORTCUTS_KEYS: &[&str] = &["toggle", "english", "persian"];
const PROVIDER_KEYS: &[&str] = &["base_url", "model"];

/// Complete persisted configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub general: GeneralConfig,
    pub engine: EngineSettings,
    pub postproc: PostprocSettings,
    pub delivery: DeliveryConfig,
    pub input: InputConfig,
    pub shortcuts: ShortcutConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            general: GeneralConfig::default(),
            engine: EngineSettings::default(),
            postproc: PostprocSettings::default(),
            delivery: DeliveryConfig::default(),
            input: InputConfig::default(),
            shortcuts: ShortcutConfig::default(),
            providers: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Effective ASR worker thread count.
    ///
    /// When `engine.threads` is `Some(n)`, `n` is returned as configured (engine
    /// adapters apply their own lower-bound handling). When `None` ("auto"), it
    /// resolves to the host's physical core count clamped to `2..=4`.
    pub fn resolve_threads(&self) -> u16 {
        resolve_threads_for(self.engine.threads)
    }

    /// Alias for [`Config::resolve_threads`].
    pub fn effective_threads(&self) -> u16 {
        self.resolve_threads()
    }
}

/// General user preferences (`[general]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub language: Language,
    pub push_to_talk: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            language: Language::En,
            push_to_talk: false,
        }
    }
}

/// Output delivery preferences (`[delivery]`).
///
/// Clipboard is always the default delivery; auto-paste is strictly opt-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DeliveryConfig {
    pub auto_paste: bool,
}

/// Input device selection (`[input]`).
///
/// `active` records which kind of input was last used so all four combinations
/// persist across restarts: default/specific microphone and default/specific
/// system output. `None` device/sink selects the server default at Start. A
/// monitor source is one specific sink (or the default sink at Start), never
/// "all system audio".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    /// Last-used input kind (defaults to microphone).
    pub active: InputKind,
    pub microphone: Option<String>,
    pub system_output: Option<String>,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            active: InputKind::Microphone,
            microphone: None,
            system_output: None,
        }
    }
}

impl InputConfig {
    /// Convert the last-used input selection to a session [`InputSource`].
    pub fn to_source(&self) -> InputSource {
        match self.active {
            InputKind::Microphone => InputSource::Microphone {
                device: self.microphone.clone(),
            },
            InputKind::SystemOutput => InputSource::SystemOutput {
                sink: self.system_output.clone(),
            },
        }
    }

    /// Record `source` as the last-used input while preserving the other kind's
    /// remembered device selection.
    pub fn update_from_source(&mut self, source: &InputSource) {
        match source {
            InputSource::Microphone { device } => {
                self.active = InputKind::Microphone;
                self.microphone = device.clone();
            }
            InputSource::SystemOutput { sink } => {
                self.active = InputKind::SystemOutput;
                self.system_output = sink.clone();
            }
        }
    }
}

impl From<&InputConfig> for InputSource {
    fn from(config: &InputConfig) -> Self {
        config.to_source()
    }
}

/// Shortcut triggers (`[shortcuts]`).
///
/// Strings are X11/preferred triggers: the X11 backend parses them and the
/// portal backend uses them as preferred hints only (returned triggers from the
/// portal are authoritative). Shortcut strings are not parsed at config load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutConfig {
    pub toggle: String,
    pub english: String,
    pub persian: String,
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        Self {
            toggle: "Ctrl+Alt+Space".to_string(),
            english: "Ctrl+Alt+E".to_string(),
            persian: "Ctrl+Alt+P".to_string(),
        }
    }
}

/// Non-secret placeholder for a provider entry (`[providers.<name>]`).
///
/// Empty (`providers` map) until Phase 5. Task 5.1 replaces this placeholder with
/// the typed provider enum. It intentionally has no key/token/secret field: API
/// keys are stored only in Secret Service via `oo7`, never in TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProviderConfig {
    pub base_url: Option<String>,
    pub model: Option<String>,
}

/// Errors produced while loading, validating, or saving configuration.
#[derive(Debug)]
pub enum ConfigError {
    /// Filesystem read/write/rename failure; carries path and OS error (never file contents).
    Io { path: PathBuf, source: io::Error },
    /// TOML syntax or document structure error.
    Parse(String),
    /// `version` differs from [`CONFIG_VERSION`].
    UnsupportedVersion { expected: u32, actual: u32 },
    /// A specific config field failed type/value validation; `field` is the dotted path.
    InvalidField { field: String, message: String },
    /// In-memory TOML serialization failed before any file was touched.
    Serialize(String),
}

impl ConfigError {
    fn invalid_field(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::InvalidField {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "config I/O error at {}: {source}", path.display())
            }
            Self::Parse(message) => write!(f, "invalid config TOML: {message}"),
            Self::UnsupportedVersion { expected, actual } => write!(
                f,
                "unsupported config version: expected version {expected}, found version {actual}"
            ),
            Self::InvalidField { field, message } => {
                write!(f, "invalid config field '{field}': {message}")
            }
            Self::Serialize(message) => write!(f, "failed to serialize config: {message}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Best-effort physical CPU core count.
///
/// On Linux this counts unique `(physical_package_id, core_id)` pairs across
/// online CPUs in `/sys/devices/system/cpu`. If topology information is not
/// available (non-Linux, container restrictions, missing sysfs), it falls back to
/// `std::thread::available_parallelism()` (or `1` if even that is unavailable).
pub fn physical_core_count() -> usize {
    if let Some(count) = sysfs_physical_core_count()
        && count > 0
    {
        return count;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

#[cfg(target_os = "linux")]
fn sysfs_physical_core_count() -> Option<usize> {
    let entries = fs::read_dir("/sys/devices/system/cpu").ok()?;
    let mut cores = HashSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(index) = name.strip_prefix("cpu") else {
            continue;
        };
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let cpu_dir = entry.path();
        // Offline CPUs have an `online` file containing "0"; cpu0 usually omits it.
        if let Ok(online) = fs::read_to_string(cpu_dir.join("online"))
            && online.trim() != "1"
        {
            continue;
        }
        let topo = cpu_dir.join("topology");
        let Ok(core_id) = fs::read_to_string(topo.join("core_id")) else {
            continue;
        };
        let Ok(core_id) = core_id.trim().parse::<u32>() else {
            continue;
        };
        let package_id = fs::read_to_string(topo.join("physical_package_id"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        cores.insert((package_id, core_id));
    }
    if cores.is_empty() {
        None
    } else {
        Some(cores.len())
    }
}

#[cfg(not(target_os = "linux"))]
fn sysfs_physical_core_count() -> Option<usize> {
    None
}

fn clamp_auto_threads(cores: usize) -> u16 {
    u16::try_from(cores)
        .unwrap_or(u16::MAX)
        .clamp(MIN_AUTO_THREADS, MAX_AUTO_THREADS)
}

/// Automatic thread count when `engine.threads` is `None`: physical cores clamped
/// to `2..=4` (so 1-core or unknown hosts yield 2 and 16-core hosts yield 4).
pub fn default_threads() -> u16 {
    clamp_auto_threads(physical_core_count())
}

/// Resolves an optional configured thread count using [`default_threads`] for `None`.
pub fn resolve_threads_for(threads: Option<u16>) -> u16 {
    threads.unwrap_or_else(default_threads)
}

/// Load config from [`config_path`].
///
/// A missing file returns [`Config::default`]. Unknown TOML keys do not fail load:
/// they are ignored, reported to **stderr** (key paths only, never values), and
/// dropped the next time the config is saved. Use [`load_config_from`] or
/// [`load_config_with_warnings`] to collect warnings programmatically instead.
pub fn load_config() -> Result<Config, ConfigError> {
    let (config, warnings) = load_config_from(&config_path())?;
    for warning in warnings {
        eprintln!("mg-asr config warning: {warning}");
    }
    Ok(config)
}

/// Load config from [`config_path`] and return warnings to the caller without
/// printing them.
pub fn load_config_with_warnings() -> Result<(Config, Vec<String>), ConfigError> {
    load_config_from(&config_path())
}

/// Load config from an explicit `path`, returning `(config, warnings)`.
///
/// A missing file (`NotFound`) returns `(Config::default(), vec![])`. Warnings
/// contain only dotted key paths, never values.
pub fn load_config_from(path: &Path) -> Result<(Config, Vec<String>), ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => parse_config_str(&text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok((Config::default(), Vec::new())),
        Err(err) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source: err,
        }),
    }
}

/// Parse and validate a TOML config document, returning `(config, warnings)`.
pub fn parse_config_str(text: &str) -> Result<(Config, Vec<String>), ConfigError> {
    let value: toml::Value =
        toml::from_str(text).map_err(|err| ConfigError::Parse(err.to_string()))?;
    let root = value
        .as_table()
        .ok_or_else(|| ConfigError::Parse("config root must be a table".to_string()))?;

    let version = match root.get("version") {
        None => CONFIG_VERSION,
        Some(v) => {
            let raw = v
                .as_integer()
                .ok_or_else(|| ConfigError::invalid_field("version", "expected an integer"))?;
            u32::try_from(raw).map_err(|_| {
                ConfigError::invalid_field("version", "expected a non-negative 32-bit integer")
            })?
        }
    };
    if version != CONFIG_VERSION {
        return Err(ConfigError::UnsupportedVersion {
            expected: CONFIG_VERSION,
            actual: version,
        });
    }

    let mut warnings = collect_unknown_keys(root);
    warnings.sort();

    let config = Config {
        version,
        general: parse_general(root)?,
        engine: parse_engine(root)?,
        postproc: parse_postproc(root)?,
        delivery: parse_delivery(root)?,
        input: parse_input(root)?,
        shortcuts: parse_shortcuts(root)?,
        providers: parse_providers(root)?,
    };

    Ok((config, warnings))
}

fn collect_unknown_keys(root: &Table) -> Vec<String> {
    let mut warnings = Vec::new();
    push_unknown(root, "", ROOT_KEYS, &mut warnings);

    let sections: [(&str, &[&str]); 6] = [
        ("general", GENERAL_KEYS),
        ("engine", ENGINE_KEYS),
        ("postproc", POSTPROC_KEYS),
        ("delivery", DELIVERY_KEYS),
        ("input", INPUT_KEYS),
        ("shortcuts", SHORTCUTS_KEYS),
    ];
    for (section_name, allowed) in sections {
        if let Some(table) = root.get(section_name).and_then(toml::Value::as_table) {
            push_unknown(table, &format!("{section_name}."), allowed, &mut warnings);
        }
    }

    if let Some(providers) = root.get("providers").and_then(toml::Value::as_table) {
        for (provider_name, entry) in providers {
            if let Some(table) = entry.as_table() {
                push_unknown(
                    table,
                    &format!("providers.{provider_name}."),
                    PROVIDER_KEYS,
                    &mut warnings,
                );
            }
        }
    }

    warnings
}

fn push_unknown(table: &Table, prefix: &str, allowed: &[&str], warnings: &mut Vec<String>) {
    for key in table.keys() {
        if !allowed.contains(&key.as_str()) {
            // Only the key path is included — never the value.
            warnings.push(format!(
                "unknown config key '{prefix}{key}' (ignored and dropped on next save)"
            ));
        }
    }
}

fn section_table<'a>(root: &'a Table, key: &'static str) -> Result<Option<&'a Table>, ConfigError> {
    match root.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_table()
            .map(Some)
            .ok_or_else(|| ConfigError::invalid_field(key, "expected a table")),
    }
}

fn field<T: serde::de::DeserializeOwned>(
    table: &Table,
    key: &str,
    full_path: &str,
) -> Result<Option<T>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(value) => value
            .clone()
            .try_into::<T>()
            .map(Some)
            .map_err(|err| ConfigError::invalid_field(full_path, err.to_string())),
    }
}

fn parse_general(root: &Table) -> Result<GeneralConfig, ConfigError> {
    let mut out = GeneralConfig::default();
    let Some(table) = section_table(root, "general")? else {
        return Ok(out);
    };
    if let Some(language) = field::<Language>(table, "language", "general.language")? {
        out.language = language;
    }
    if let Some(push_to_talk) = field::<bool>(table, "push_to_talk", "general.push_to_talk")? {
        out.push_to_talk = push_to_talk;
    }
    Ok(out)
}

fn parse_engine(root: &Table) -> Result<EngineSettings, ConfigError> {
    let mut out = EngineSettings::default();
    let Some(table) = section_table(root, "engine")? else {
        return Ok(out);
    };
    if let Some(threads) = field::<u16>(table, "threads", "engine.threads")? {
        out.threads = Some(threads);
    }
    if let Some(beam) = field::<u8>(table, "beam", "engine.beam")? {
        out.beam = beam;
    }
    if let Some(low_cpu) = field::<bool>(table, "low_cpu", "engine.low_cpu")? {
        out.low_cpu = low_cpu;
    }
    Ok(out)
}

fn parse_postproc(root: &Table) -> Result<PostprocSettings, ConfigError> {
    let mut out = PostprocSettings::default();
    let Some(table) = section_table(root, "postproc")? else {
        return Ok(out);
    };
    if let Some(enabled) = field::<bool>(table, "enabled", "postproc.enabled")? {
        out.enabled = enabled;
    }
    if let Some(normalize) = field::<bool>(table, "normalize", "postproc.normalize")? {
        out.normalize = normalize;
    }
    if let Some(english) =
        field::<bool>(table, "english_punctuation", "postproc.english_punctuation")?
    {
        out.english_punctuation = english;
    }
    if let Some(persian) =
        field::<bool>(table, "persian_punctuation", "postproc.persian_punctuation")?
    {
        out.persian_punctuation = persian;
    }
    Ok(out)
}

fn parse_delivery(root: &Table) -> Result<DeliveryConfig, ConfigError> {
    let mut out = DeliveryConfig::default();
    let Some(table) = section_table(root, "delivery")? else {
        return Ok(out);
    };
    if let Some(auto_paste) = field::<bool>(table, "auto_paste", "delivery.auto_paste")? {
        out.auto_paste = auto_paste;
    }
    Ok(out)
}

fn parse_input(root: &Table) -> Result<InputConfig, ConfigError> {
    let mut out = InputConfig::default();
    let Some(table) = section_table(root, "input")? else {
        return Ok(out);
    };
    let has_active = table.contains_key("active");
    if let Some(active) = field::<InputKind>(table, "active", "input.active")? {
        out.active = active;
    }
    out.microphone = field::<String>(table, "microphone", "input.microphone")?;
    out.system_output = field::<String>(table, "system_output", "input.system_output")?;
    // Backward compatibility for configs written before `active` existed:
    // a configured system output with no microphone means system output was active.
    if !has_active && out.microphone.is_none() && out.system_output.is_some() {
        out.active = InputKind::SystemOutput;
    }
    Ok(out)
}

fn parse_shortcuts(root: &Table) -> Result<ShortcutConfig, ConfigError> {
    let mut out = ShortcutConfig::default();
    let Some(table) = section_table(root, "shortcuts")? else {
        return Ok(out);
    };
    if let Some(toggle) = field::<String>(table, "toggle", "shortcuts.toggle")? {
        out.toggle = toggle;
    }
    if let Some(english) = field::<String>(table, "english", "shortcuts.english")? {
        out.english = english;
    }
    if let Some(persian) = field::<String>(table, "persian", "shortcuts.persian")? {
        out.persian = persian;
    }
    Ok(out)
}

fn parse_providers(root: &Table) -> Result<BTreeMap<String, ProviderConfig>, ConfigError> {
    let mut out = BTreeMap::new();
    let Some(table) = section_table(root, "providers")? else {
        return Ok(out);
    };
    for (name, value) in table {
        let field_path = format!("providers.{name}");
        let Some(entry_table) = value.as_table() else {
            return Err(ConfigError::invalid_field(field_path, "expected a table"));
        };
        let mut entry = ProviderConfig::default();
        let base_url_path = format!("providers.{name}.base_url");
        let model_path = format!("providers.{name}.model");
        entry.base_url = field::<String>(entry_table, "base_url", &base_url_path)?;
        entry.model = field::<String>(entry_table, "model", &model_path)?;
        out.insert(name.clone(), entry);
    }
    Ok(out)
}

/// Save `config` to `path` atomically via temp-file-plus-rename in `path`'s directory.
///
/// Serialization to an in-memory `String` happens **first**; any serialization
/// failure returns before touching the filesystem. The destination directory
/// must already exist (otherwise a clear [`ConfigError::Io`] naming the directory
/// is returned; use [`save_config`] to create the XDG config directory first).
/// The temporary file is opened with `create_new` and Unix mode `0600` (config is
/// non-secret, but restrictive permissions are always safe), written completely,
/// flushed/synced, and renamed over `path`. On any failure the temporary file is
/// removed and any pre-existing destination file is left intact.
pub fn save_config_atomic(path: &Path, config: &Config) -> Result<(), ConfigError> {
    save_config_atomic_with(path, config, |cfg| {
        toml::to_string_pretty(cfg).map_err(|err| ConfigError::Serialize(err.to_string()))
    })
}

/// Save config to the XDG config path ([`config_path`]), creating its parent
/// `mg-asr` config directory first if needed.
pub fn save_config(config: &Config) -> Result<(), ConfigError> {
    let path = config_path();
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| ConfigError::Io {
            path: parent.to_path_buf(),
            source: io::Error::new(
                err.kind(),
                format!("cannot create config directory {}: {err}", parent.display()),
            ),
        })?;
    }
    save_config_atomic(&path, config)
}

fn save_config_atomic_with<F>(path: &Path, config: &Config, serialize: F) -> Result<(), ConfigError>
where
    F: FnOnce(&Config) -> Result<String, ConfigError>,
{
    // Serialize completely before inspecting or touching the destination.
    let mut text = serialize(config)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }

    if path.file_name().is_none() {
        return Err(ConfigError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("config path {} has no file name", path.display()),
            ),
        });
    }
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let metadata = fs::metadata(parent).map_err(|err| {
        let kind = err.kind();
        let detail = if kind == io::ErrorKind::NotFound {
            format!("config directory {} does not exist", parent.display())
        } else {
            format!("cannot access config directory {}: {err}", parent.display())
        };
        ConfigError::Io {
            path: parent.to_path_buf(),
            source: io::Error::new(kind, detail),
        }
    })?;
    if !metadata.is_dir() {
        return Err(ConfigError::Io {
            path: parent.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("config directory {} is not a directory", parent.display()),
            ),
        });
    }

    let mut opened = None;
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".mg-asr-config-{}-{counter}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(ConfigError::Io {
                    path: candidate,
                    source: io::Error::new(
                        err.kind(),
                        format!(
                            "cannot create temporary config file in {}: {err}",
                            parent.display()
                        ),
                    ),
                });
            }
        }
    }

    let Some((temp_path, mut file)) = opened else {
        return Err(ConfigError::Io {
            path: parent.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "could not allocate a unique temporary file in {}",
                    parent.display()
                ),
            ),
        });
    };

    let write_result = file
        .write_all(text.as_bytes())
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(ConfigError::Io {
            path: temp_path,
            source: io::Error::new(
                err.kind(),
                format!("failed to write temporary config file: {err}"),
            ),
        });
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(ConfigError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(
                err.kind(),
                format!(
                    "failed to atomically replace config {}: {err}",
                    path.display()
                ),
            ),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static UNIT_LOCK: Mutex<()> = Mutex::new(());
    static UNIT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = UNIT_TEMP_ID.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir()
                .join(format!("mg-asr-config-unit-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn serialization_failure_leaves_old_file_untouched_and_no_temp_files() {
        let _guard = UNIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new();
        let path = tmp.0.join("config.toml");
        fs::write(&path, b"old-config-bytes").unwrap();
        let before = entry_names(&tmp.0);

        let result = save_config_atomic_with(&path, &Config::default(), |_| {
            Err(ConfigError::Serialize(
                "injected serializer failure".to_string(),
            ))
        });

        assert!(matches!(result, Err(ConfigError::Serialize(_))));
        assert_eq!(fs::read(&path).unwrap(), b"old-config-bytes");
        assert_eq!(entry_names(&tmp.0), before);
    }

    #[test]
    fn serialization_runs_before_any_filesystem_access() {
        let _guard = UNIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new();
        let missing_target = tmp.0.join("not-created").join("config.toml");

        let result = save_config_atomic_with(&missing_target, &Config::default(), |_| {
            Err(ConfigError::Serialize(
                "serializer failed first".to_string(),
            ))
        });

        // Must surface Serialize, not a missing-directory Io error, proving that
        // serialization completes before any directory/file operation.
        assert!(
            matches!(result, Err(ConfigError::Serialize(ref m)) if m == "serializer failed first")
        );
        assert!(!tmp.0.join("not-created").exists());
        assert!(entry_names(&tmp.0).is_empty());
    }

    #[test]
    fn auto_thread_clamp_bounds() {
        assert_eq!(clamp_auto_threads(1), 2);
        assert_eq!(clamp_auto_threads(2), 2);
        assert_eq!(clamp_auto_threads(3), 3);
        assert_eq!(clamp_auto_threads(4), 4);
        assert_eq!(clamp_auto_threads(128), 4);
        assert_eq!(clamp_auto_threads(usize::MAX), 4);
    }
}
