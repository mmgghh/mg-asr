//! v1.0 release-gate schema, threshold table, and machine-readable evaluator.
//!
//! The evaluator reads the recorded scenario JSON (`bench/scenarios/v1.0.json`
//! for this release) and regression corpora, checks every threshold in
//! [`THRESHOLDS`], and rejects missing required scenarios as well as any
//! scenario marked `FAIL`, `NOT RUN`, or `UNKNOWN`. It applies the deterministic
//! `mg-asr-post` normalization/English tidy helpers to each corpus case, but
//! never loads neural models, hardware, D-Bus, or desktop probes itself and is
//! deterministic for default workspace tests.

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use mg_asr_core::Language;
use mg_asr_post::normalize;
use mg_asr_punct_core::words_equivalent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Scenario schema version accepted by this evaluator.
pub const SCENARIO_SCHEMA_VERSION: u32 = 1;

/// Optional Persian async scenario identifier, required when the pack ships.
pub const PERSIAN_SCENARIO_ID: &str = "persian-async";

/// Scenario identifiers that must be present and passing for a v1.0 release.
///
/// `persian-async` is additionally required when `persian_pack_shipped` is
/// true; see [`PERSIAN_SCENARIO_ID`].
pub const REQUIRED_SCENARIO_IDS: &[&str] = &[
    "file-en-postproc-on",
    "file-en-postproc-off",
    "file-fa-postproc-on",
    "stream-en",
    "stream-fa",
    "long-file-1h",
    "daemon-idle-en-pack",
    "daemon-idle-postproc-disabled",
    "desktop-gnome-wayland",
    "desktop-gnome-x11",
    "desktop-kde-wayland",
    "desktop-kde-x11",
    "clean-install-vm",
    "hardware-bluetooth",
];

/// Regression corpora languages that must be present and word-equivalent.
pub const REQUIRED_REGRESSION_LANGUAGES: &[&str] = &["en", "fa"];

/// The single constant threshold table for the v1.0 release gate.
///
/// `tools/release-checklist.md` mirrors these fields and is checked by the
/// gate tests. Persian thresholds apply only when the optional pack ships.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    /// RTF p95 must be at most this value.
    pub max_rtf_p95: f64,
    /// Stop-to-final latency p95 must be at most this many milliseconds.
    pub max_final_latency_p95_ms: f64,
    /// Idle daemon RSS with English punctuation pack loaded (MiB).
    pub max_idle_rss_en_pack_mib: f64,
    /// Idle daemon RSS with post-processing disabled (MiB).
    pub max_idle_rss_postproc_disabled_mib: f64,
    /// Idle CPU averaged over the sampling window (percent).
    pub max_idle_cpu_pct: f64,
    /// Minimum idle CPU averaging window (seconds).
    pub idle_cpu_window_secs: f64,
    /// Long-file RSS growth must be strictly less than this (MiB).
    pub max_long_file_rss_growth_mib: f64,
    /// Minimum long-file synthetic input duration (seconds, 1 hour).
    pub long_file_min_duration_secs: f64,
    /// Optional Persian async punctuation latency p95 (milliseconds, <= 2 s).
    pub max_persian_async_p95_ms: f64,
    /// Optional Persian async RSS increase (MiB, only if pack is shipped).
    pub max_persian_rss_increase_mib: f64,
}

/// The one threshold table used by the evaluator and release checklist.
pub const THRESHOLDS: Thresholds = Thresholds {
    max_rtf_p95: 0.35,
    max_final_latency_p95_ms: 300.0,
    max_idle_rss_en_pack_mib: 160.0,
    max_idle_rss_postproc_disabled_mib: 100.0,
    max_idle_cpu_pct: 1.0,
    idle_cpu_window_secs: 10.0,
    max_long_file_rss_growth_mib: 64.0,
    long_file_min_duration_secs: 3600.0,
    max_persian_async_p95_ms: 2000.0,
    max_persian_rss_increase_mib: 512.0,
};

/// Errors reading or parsing the recorded scenario document.
#[derive(Debug)]
pub enum GateError {
    /// Scenario file could not be read.
    Read { path: PathBuf, source: io::Error },
    /// JSON syntax or enum/type error.
    Parse(String),
    /// Valid JSON with an unsupported or inconsistent shape.
    Shape(String),
    /// Serializing the machine-readable report failed.
    Serialize(String),
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(
                    f,
                    "failed to read scenario file {}: {source}",
                    path.display()
                )
            }
            Self::Parse(message) => write!(f, "invalid scenario JSON: {message}"),
            Self::Shape(message) => write!(f, "invalid scenario shape: {message}"),
            Self::Serialize(message) => write!(f, "failed to serialize gate report: {message}"),
        }
    }
}

impl std::error::Error for GateError {}

/// Top-level recorded v1.0 scenario document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioDocument {
    pub schema_version: u32,
    pub release: String,
    pub persian_pack_shipped: bool,
    #[serde(default)]
    pub recorded_at: Option<String>,
    #[serde(default)]
    pub build: Option<BuildInfo>,
    pub regression_corpora: Vec<RegressionCorpusRef>,
    pub scenarios: Vec<ScenarioRecord>,
}

/// Recorded release build metadata (informational; scenario records carry the
/// binary hash used for that scenario).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BuildInfo {
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub binary_path: String,
    #[serde(default)]
    pub binary_sha256: String,
    #[serde(default)]
    pub built_at: Option<String>,
    #[serde(default)]
    pub deb_packages: Vec<Value>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// Regression corpus file reference, relative to the scenario file directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionCorpusRef {
    pub language: String,
    pub path: String,
}

/// Gate check kind attached to each recorded scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioKind {
    /// File transcription path (`mg-asr file`), gated on RTF.
    FileTranscription,
    /// Streaming engine benchmark, gated on RTF and stop-to-final p95 latency.
    EngineBench,
    /// Idle daemon with the English punctuation pack loaded.
    IdleDaemonEnPack,
    /// Idle daemon with post-processing disabled.
    IdleDaemonPostprocDisabled,
    /// Long synthetic file RSS growth check.
    LongFile,
    /// Optional asynchronous Persian punctuation check.
    PersianAsync,
    /// One of the four desktop-session packaged-build verification cells.
    DesktopSession,
    /// Manual clean-install VM or hardware/Bluetooth verification gate.
    ManualGate,
}

impl ScenarioKind {
    /// Expected kind for a fixed scenario id, when the id is reserved.
    pub fn expected_for_id(id: &str) -> Option<Self> {
        match id {
            "file-en-postproc-on" | "file-en-postproc-off" | "file-fa-postproc-on" => {
                Some(Self::FileTranscription)
            }
            "stream-en" | "stream-fa" => Some(Self::EngineBench),
            "long-file-1h" => Some(Self::LongFile),
            "daemon-idle-en-pack" => Some(Self::IdleDaemonEnPack),
            "daemon-idle-postproc-disabled" => Some(Self::IdleDaemonPostprocDisabled),
            PERSIAN_SCENARIO_ID => Some(Self::PersianAsync),
            "desktop-gnome-wayland"
            | "desktop-gnome-x11"
            | "desktop-kde-wayland"
            | "desktop-kde-x11" => Some(Self::DesktopSession),
            "clean-install-vm" | "hardware-bluetooth" => Some(Self::ManualGate),
            _ => None,
        }
    }
}

/// Recorded scenario pass/fail/not-run marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScenarioStatus {
    #[serde(rename = "PASS")]
    Pass,
    #[serde(rename = "FAIL")]
    Fail,
    #[serde(rename = "NOT RUN")]
    NotRun,
    #[serde(rename = "UNKNOWN")]
    Unknown,
}

/// One scenario record in the release matrix.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioRecord {
    pub id: String,
    pub kind: ScenarioKind,
    pub platform: String,
    pub session_type: String,
    pub binary_hash: String,
    pub settings: Value,
    pub status: ScenarioStatus,
    #[serde(default)]
    pub metrics: Metrics,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// Recorded p50/p95 metric pair.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub p50: f64,
    pub p95: f64,
}

/// Metric fields recorded for a scenario. Fields not applicable to a kind are
/// serialized as `null`.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Metrics {
    /// Primary p50/p95 latency for the scenario (file wall time, async
    /// punctuation latency, or stop-to-final latency for stream runs).
    #[serde(default)]
    pub latency_ms: Option<LatencyStats>,
    /// Explicit stop-to-final p50/p95 latency (required by engine benchmarks).
    #[serde(default)]
    pub final_latency_ms: Option<LatencyStats>,
    /// p50/p95 real-time factor.
    #[serde(default)]
    pub rtf: Option<LatencyStats>,
    /// Resident set size (MiB) for idle/long-file scenarios.
    #[serde(default)]
    pub rss_mib: Option<f64>,
    /// Idle CPU percentage averaged over the recorded window.
    #[serde(default)]
    pub idle_cpu_pct: Option<f64>,
    /// Idle CPU averaging window (seconds; must be at least 10 s).
    #[serde(default)]
    pub idle_cpu_window_secs: Option<f64>,
    /// RSS growth over the long-file input (MiB).
    #[serde(default)]
    pub rss_growth_mib: Option<f64>,
    /// Long-file synthetic input duration (seconds).
    #[serde(default)]
    pub input_duration_secs: Option<f64>,
    /// Optional Persian worker RSS increase over the daemon (MiB).
    #[serde(default)]
    pub rss_increase_mib: Option<f64>,
}

/// Machine-readable gate reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateReason {
    pub code: String,
    pub scenario: Option<String>,
    pub message: String,
}

impl GateReason {
    fn new(code: impl Into<String>, scenario: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            scenario: scenario.map(str::to_owned),
            message: message.into(),
        }
    }
}

/// Evaluation of one scenario record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioEvaluation {
    pub id: String,
    pub kind: ScenarioKind,
    pub recorded_status: ScenarioStatus,
    pub passed: bool,
    pub reasons: Vec<GateReason>,
}

/// Evaluation of one regression corpus file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionCorpusEvaluation {
    pub language: String,
    pub path: String,
    pub cases: usize,
    pub passed: bool,
    pub reasons: Vec<GateReason>,
}

/// Machine-readable overall release-gate report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateReport {
    pub pass: bool,
    pub release: String,
    pub schema_version: u32,
    pub persian_pack_shipped: bool,
    pub thresholds: Thresholds,
    pub required_scenarios: Vec<String>,
    pub scenario_results: Vec<ScenarioEvaluation>,
    pub regression_results: Vec<RegressionCorpusEvaluation>,
    pub reasons: Vec<GateReason>,
}

#[derive(Debug, Deserialize)]
struct CorpusCase {
    #[serde(default)]
    id: String,
    #[serde(default)]
    language: String,
    raw: String,
    expected: String,
}

/// Parse and shape-validate a scenario JSON document.
pub fn parse_scenario_document(json: &str) -> Result<ScenarioDocument, GateError> {
    let document: ScenarioDocument =
        serde_json::from_str(json).map_err(|err| GateError::Parse(err.to_string()))?;
    validate_document(&document)?;
    Ok(document)
}

/// Read, parse, and evaluate a scenario JSON file. Regression corpus paths are
/// resolved relative to the scenario file's directory.
pub fn evaluate_scenario_file(path: &Path) -> Result<GateReport, GateError> {
    let text = std::fs::read_to_string(path).map_err(|source| GateError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let document = parse_scenario_document(&text)?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    evaluate_document(&document, base_dir)
}

/// Parse and evaluate scenario JSON with regression corpora relative to `base_dir`.
pub fn evaluate_scenario_json(json: &str, base_dir: &Path) -> Result<GateReport, GateError> {
    let document = parse_scenario_document(json)?;
    evaluate_document(&document, base_dir)
}

/// Validate shape invariants that serde's type parser alone does not catch.
fn validate_document(document: &ScenarioDocument) -> Result<(), GateError> {
    if document.schema_version != SCENARIO_SCHEMA_VERSION {
        return Err(GateError::Shape(format!(
            "unsupported schema_version {} (expected {})",
            document.schema_version, SCENARIO_SCHEMA_VERSION
        )));
    }
    if document.release.trim().is_empty() {
        return Err(GateError::Shape("release must not be empty".to_owned()));
    }

    let mut seen_ids = BTreeSet::new();
    for scenario in &document.scenarios {
        if scenario.id.trim().is_empty() {
            return Err(GateError::Shape("scenario id must not be empty".to_owned()));
        }
        if !seen_ids.insert(scenario.id.as_str()) {
            return Err(GateError::Shape(format!(
                "duplicate scenario id '{}'",
                scenario.id
            )));
        }
        if scenario.platform.trim().is_empty() {
            return Err(GateError::Shape(format!(
                "scenario '{}' has empty platform",
                scenario.id
            )));
        }
        if scenario.session_type.trim().is_empty() {
            return Err(GateError::Shape(format!(
                "scenario '{}' has empty session_type",
                scenario.id
            )));
        }
        if scenario.binary_hash.trim().is_empty() {
            return Err(GateError::Shape(format!(
                "scenario '{}' has empty binary_hash",
                scenario.id
            )));
        }
        if !scenario.settings.is_object() {
            return Err(GateError::Shape(format!(
                "scenario '{}' settings must be a JSON object",
                scenario.id
            )));
        }
        let Some(expected) = ScenarioKind::expected_for_id(&scenario.id) else {
            return Err(GateError::Shape(format!(
                "scenario '{}' has an unknown id",
                scenario.id
            )));
        };
        if scenario.kind != expected {
            return Err(GateError::Shape(format!(
                "scenario '{}' has kind {:?}, expected {:?}",
                scenario.id, scenario.kind, expected
            )));
        }
    }

    let mut seen_corpora = BTreeSet::new();
    for corpus in &document.regression_corpora {
        if corpus.language.trim().is_empty() {
            return Err(GateError::Shape(
                "regression corpus language must not be empty".to_owned(),
            ));
        }
        if !REQUIRED_REGRESSION_LANGUAGES.contains(&corpus.language.as_str()) {
            return Err(GateError::Shape(format!(
                "unsupported regression corpus language '{}'",
                corpus.language
            )));
        }
        if corpus.path.trim().is_empty() {
            return Err(GateError::Shape(format!(
                "regression corpus '{}' has empty path",
                corpus.language
            )));
        }
        if !seen_corpora.insert(corpus.language.as_str()) {
            return Err(GateError::Shape(format!(
                "duplicate regression corpus language '{}'",
                corpus.language
            )));
        }
    }

    Ok(())
}

/// Validate an already-parsed document and produce the machine-readable report.
pub fn evaluate_document(
    document: &ScenarioDocument,
    base_dir: &Path,
) -> Result<GateReport, GateError> {
    validate_document(document)?;

    let mut required_scenarios: Vec<String> = REQUIRED_SCENARIO_IDS
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    if document.persian_pack_shipped {
        required_scenarios.push(PERSIAN_SCENARIO_ID.to_owned());
    }

    let mut reasons = Vec::new();
    let mut scenario_results = Vec::with_capacity(document.scenarios.len());
    let mut seen_ids = BTreeSet::new();

    for scenario in &document.scenarios {
        seen_ids.insert(scenario.id.as_str());
        let evaluation = evaluate_scenario(scenario);
        reasons.extend(evaluation.reasons.iter().cloned());
        scenario_results.push(evaluation);
    }

    for required in &required_scenarios {
        if !seen_ids.contains(required.as_str()) {
            reasons.push(GateReason::new(
                "missing_required_scenario",
                None,
                format!("required scenario '{required}' is missing from the scenario file"),
            ));
        }
    }

    let mut regression_results = Vec::new();
    let mut seen_languages = BTreeSet::new();
    for corpus in &document.regression_corpora {
        seen_languages.insert(corpus.language.as_str());
        let evaluation = evaluate_regression_corpus(corpus, base_dir);
        reasons.extend(evaluation.reasons.iter().cloned());
        regression_results.push(evaluation);
    }
    for language in REQUIRED_REGRESSION_LANGUAGES {
        if !seen_languages.contains(*language) {
            let reason = GateReason::new(
                "missing_regression_corpus",
                None,
                format!("required regression corpus language '{language}' is missing"),
            );
            regression_results.push(RegressionCorpusEvaluation {
                language: (*language).to_owned(),
                path: String::new(),
                cases: 0,
                passed: false,
                reasons: vec![reason.clone()],
            });
            reasons.push(reason);
        }
    }

    let pass = reasons.is_empty();
    Ok(GateReport {
        pass,
        release: document.release.clone(),
        schema_version: document.schema_version,
        persian_pack_shipped: document.persian_pack_shipped,
        thresholds: THRESHOLDS,
        required_scenarios,
        scenario_results,
        regression_results,
        reasons,
    })
}

fn evaluate_scenario(scenario: &ScenarioRecord) -> ScenarioEvaluation {
    let mut reasons = Vec::new();

    match scenario.status {
        ScenarioStatus::Pass => {}
        ScenarioStatus::Fail => reasons.push(GateReason::new(
            "scenario_failed",
            Some(&scenario.id),
            "scenario recorded status FAIL",
        )),
        ScenarioStatus::NotRun => reasons.push(GateReason::new(
            "scenario_not_run",
            Some(&scenario.id),
            "scenario was not run; NOT RUN is not a pass",
        )),
        ScenarioStatus::Unknown => reasons.push(GateReason::new(
            "scenario_unknown",
            Some(&scenario.id),
            "scenario recorded status UNKNOWN; no pass evidence exists",
        )),
    }

    if scenario.status == ScenarioStatus::Pass {
        if !scenario
            .evidence
            .iter()
            .any(|entry| !entry.trim().is_empty())
        {
            reasons.push(GateReason::new(
                "missing_evidence",
                Some(&scenario.id),
                "passing scenario must cite at least one evidence path",
            ));
        }
        evaluate_scenario_metrics(scenario, &mut reasons);
    } else if scenario.status == ScenarioStatus::Fail {
        // Still report threshold violations for failed scenarios so the
        // machine-readable reasons explain the failure; NOT RUN/UNKNOWN records
        // carry no metrics and only report their status reason.
        evaluate_scenario_metrics(scenario, &mut reasons);
    }

    let passed = reasons.is_empty();
    ScenarioEvaluation {
        id: scenario.id.clone(),
        kind: scenario.kind,
        recorded_status: scenario.status,
        passed,
        reasons,
    }
}

fn evaluate_scenario_metrics(scenario: &ScenarioRecord, reasons: &mut Vec<GateReason>) {
    let metrics = &scenario.metrics;
    match scenario.kind {
        ScenarioKind::EngineBench => {
            check_rtf(scenario, reasons);
            if let Err(reason) = require_latency_stats(scenario, metrics.latency_ms, "latency_ms") {
                reasons.push(reason);
            }
            match check_latency_pair(scenario, metrics.final_latency_ms, "final_latency_ms") {
                Err(reason) => reasons.push(reason),
                Ok(stats) => {
                    if stats.p95 > THRESHOLDS.max_final_latency_p95_ms {
                        reasons.push(threshold_reason(
                            "final_latency_exceeds_max",
                            scenario,
                            format!(
                                "final latency p95 {:.1} ms exceeds maximum {} ms",
                                stats.p95, THRESHOLDS.max_final_latency_p95_ms
                            ),
                        ));
                    }
                }
            }
        }
        ScenarioKind::FileTranscription => {
            check_rtf(scenario, reasons);
            if let Err(reason) = require_latency_stats(scenario, metrics.latency_ms, "latency_ms") {
                reasons.push(reason);
            }
        }
        ScenarioKind::IdleDaemonEnPack => {
            check_idle_daemon(scenario, reasons, THRESHOLDS.max_idle_rss_en_pack_mib);
        }
        ScenarioKind::IdleDaemonPostprocDisabled => {
            check_idle_daemon(
                scenario,
                reasons,
                THRESHOLDS.max_idle_rss_postproc_disabled_mib,
            );
        }
        ScenarioKind::LongFile => {
            match require_metric(scenario, metrics.input_duration_secs, "input_duration_secs") {
                Err(reason) => reasons.push(reason),
                Ok(duration) => {
                    if duration < THRESHOLDS.long_file_min_duration_secs {
                        reasons.push(threshold_reason(
                            "long_file_duration_too_short",
                            scenario,
                            format!(
                                "long-file input duration {:.0} s is below required {} s",
                                duration, THRESHOLDS.long_file_min_duration_secs
                            ),
                        ));
                    }
                }
            }
            match require_metric(scenario, metrics.rss_growth_mib, "rss_growth_mib") {
                Err(reason) => reasons.push(reason),
                Ok(growth) => {
                    if growth >= THRESHOLDS.max_long_file_rss_growth_mib {
                        reasons.push(threshold_reason(
                            "long_file_rss_growth_exceeds_max",
                            scenario,
                            format!(
                                "long-file RSS growth {:.2} MiB is not below strict limit {} MiB",
                                growth, THRESHOLDS.max_long_file_rss_growth_mib
                            ),
                        ));
                    }
                }
            }
        }
        ScenarioKind::PersianAsync => {
            match check_latency_pair(scenario, metrics.latency_ms, "latency_ms") {
                Err(reason) => reasons.push(reason),
                Ok(stats) => {
                    if stats.p95 > THRESHOLDS.max_persian_async_p95_ms {
                        reasons.push(threshold_reason(
                            "persian_async_p95_exceeds_max",
                            scenario,
                            format!(
                                "Persian async latency p95 {:.1} ms exceeds maximum {} ms",
                                stats.p95, THRESHOLDS.max_persian_async_p95_ms
                            ),
                        ));
                    }
                }
            }
            match require_metric(scenario, metrics.rss_increase_mib, "rss_increase_mib") {
                Err(reason) => reasons.push(reason),
                Ok(increase) => {
                    if increase > THRESHOLDS.max_persian_rss_increase_mib {
                        reasons.push(threshold_reason(
                            "persian_rss_increase_exceeds_max",
                            scenario,
                            format!(
                                "Persian async RSS increase {:.1} MiB exceeds maximum {} MiB",
                                increase, THRESHOLDS.max_persian_rss_increase_mib
                            ),
                        ));
                    }
                }
            }
        }
        ScenarioKind::DesktopSession | ScenarioKind::ManualGate => {}
    }
}

fn threshold_reason(code: &str, scenario: &ScenarioRecord, message: String) -> GateReason {
    GateReason::new(code, Some(&scenario.id), message)
}

fn check_rtf(scenario: &ScenarioRecord, reasons: &mut Vec<GateReason>) {
    match check_latency_pair(scenario, scenario.metrics.rtf, "rtf") {
        Err(reason) => reasons.push(reason),
        Ok(stats) => {
            if stats.p95 > THRESHOLDS.max_rtf_p95 {
                reasons.push(threshold_reason(
                    "rtf_exceeds_max",
                    scenario,
                    format!(
                        "RTF p95 {:.3} exceeds maximum {}",
                        stats.p95, THRESHOLDS.max_rtf_p95
                    ),
                ));
            }
        }
    }
}

fn check_idle_daemon(scenario: &ScenarioRecord, reasons: &mut Vec<GateReason>, max_rss: f64) {
    let metrics = &scenario.metrics;
    match require_metric(scenario, metrics.rss_mib, "rss_mib") {
        Err(reason) => reasons.push(reason),
        Ok(rss) => {
            if rss > max_rss {
                reasons.push(threshold_reason(
                    "idle_rss_exceeds_max",
                    scenario,
                    format!(
                        "idle daemon RSS {:.1} MiB exceeds maximum {:.1} MiB",
                        rss, max_rss
                    ),
                ));
            }
        }
    }
    match require_metric(scenario, metrics.idle_cpu_pct, "idle_cpu_pct") {
        Err(reason) => reasons.push(reason),
        Ok(cpu) => {
            if cpu > THRESHOLDS.max_idle_cpu_pct {
                reasons.push(threshold_reason(
                    "idle_cpu_exceeds_max",
                    scenario,
                    format!(
                        "idle CPU {:.2}% exceeds maximum {:.2}%",
                        cpu, THRESHOLDS.max_idle_cpu_pct
                    ),
                ));
            }
        }
    }
    match require_metric(
        scenario,
        metrics.idle_cpu_window_secs,
        "idle_cpu_window_secs",
    ) {
        Err(reason) => reasons.push(reason),
        Ok(window) => {
            if window < THRESHOLDS.idle_cpu_window_secs {
                reasons.push(threshold_reason(
                    "idle_cpu_window_too_short",
                    scenario,
                    format!(
                        "idle CPU averaging window {:.1} s is shorter than required {:.1} s",
                        window, THRESHOLDS.idle_cpu_window_secs
                    ),
                ));
            }
        }
    }
}

fn require_metric(
    scenario: &ScenarioRecord,
    value: Option<f64>,
    field: &str,
) -> Result<f64, GateReason> {
    let Some(value) = value else {
        return Err(GateReason::new(
            "missing_metric",
            Some(&scenario.id),
            format!("missing required metric '{field}'"),
        ));
    };
    if !value.is_finite() || value < 0.0 {
        return Err(GateReason::new(
            "invalid_metric",
            Some(&scenario.id),
            format!("metric '{field}' must be a finite non-negative number, got {value}"),
        ));
    }
    Ok(value)
}

fn require_latency_stats(
    scenario: &ScenarioRecord,
    value: Option<LatencyStats>,
    field: &str,
) -> Result<LatencyStats, GateReason> {
    let Some(stats) = value else {
        return Err(GateReason::new(
            "missing_metric",
            Some(&scenario.id),
            format!("missing required p50/p95 metric '{field}'"),
        ));
    };
    if !stats.p50.is_finite()
        || !stats.p95.is_finite()
        || stats.p50 < 0.0
        || stats.p95 < 0.0
        || stats.p50 > stats.p95
    {
        return Err(GateReason::new(
            "invalid_metric",
            Some(&scenario.id),
            format!(
                "metric '{field}' must have finite non-negative p50 <= p95, got p50={} p95={}",
                stats.p50, stats.p95
            ),
        ));
    }
    Ok(stats)
}

// Alias name used by callers/tests for clarity.
fn check_latency_pair(
    scenario: &ScenarioRecord,
    value: Option<LatencyStats>,
    field: &str,
) -> Result<LatencyStats, GateReason> {
    require_latency_stats(scenario, value, field)
}

fn evaluate_regression_corpus(
    corpus: &RegressionCorpusRef,
    base_dir: &Path,
) -> RegressionCorpusEvaluation {
    let path_text = corpus.path.clone();
    let configured = Path::new(&corpus.path);
    let path = if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        base_dir.join(configured)
    };
    let mut reasons = Vec::new();
    let mut cases = 0usize;

    let language = match corpus.language.as_str() {
        "en" => Language::En,
        "fa" => Language::Fa,
        other => {
            reasons.push(GateReason::new(
                "regression_corpus_error",
                None,
                format!("unsupported regression corpus language '{other}'"),
            ));
            return RegressionCorpusEvaluation {
                language: corpus.language.clone(),
                path: path_text,
                cases,
                passed: false,
                reasons,
            };
        }
    };

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            reasons.push(GateReason::new(
                "regression_corpus_error",
                None,
                format!(
                    "{} regression corpus {} could not be read: {err}",
                    corpus.language,
                    path.display()
                ),
            ));
            return RegressionCorpusEvaluation {
                language: corpus.language.clone(),
                path: path_text,
                cases,
                passed: false,
                reasons,
            };
        }
    };

    let mut seen_ids = BTreeSet::new();
    for (line_index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let case: CorpusCase = match serde_json::from_str(line) {
            Ok(case) => case,
            Err(err) => {
                reasons.push(GateReason::new(
                    "regression_corpus_error",
                    None,
                    format!(
                        "{} regression corpus line {} is not valid corpus JSON: {err}",
                        corpus.language,
                        line_index + 1
                    ),
                ));
                continue;
            }
        };
        cases += 1;
        let case_id = if case.id.trim().is_empty() {
            format!("line {}", line_index + 1)
        } else {
            case.id.clone()
        };
        if case.id.trim().is_empty() {
            reasons.push(GateReason::new(
                "regression_corpus_error",
                None,
                format!(
                    "{} regression case at line {} is missing id",
                    corpus.language,
                    line_index + 1
                ),
            ));
        } else if !seen_ids.insert(case.id.clone()) {
            reasons.push(GateReason::new(
                "regression_corpus_error",
                None,
                format!(
                    "{} regression corpus has duplicate case id {case_id}",
                    corpus.language
                ),
            ));
        }
        if case.language.trim().is_empty() {
            reasons.push(GateReason::new(
                "regression_corpus_error",
                None,
                format!(
                    "{} regression case {case_id} is missing language",
                    corpus.language
                ),
            ));
        } else if case.language != corpus.language {
            reasons.push(GateReason::new(
                "regression_corpus_error",
                None,
                format!(
                    "{} regression case {case_id} has language '{}'",
                    corpus.language, case.language
                ),
            ));
        }
        if case.raw.trim().is_empty() || case.expected.trim().is_empty() {
            reasons.push(GateReason::new(
                "regression_corpus_error",
                None,
                format!(
                    "{} regression case {case_id} has empty raw or expected text",
                    corpus.language
                ),
            ));
            continue;
        }
        if case.expected.trim() == case.raw.trim() {
            reasons.push(GateReason::new(
                "regression_case_unchanged",
                None,
                format!(
                    "{} regression case {case_id} has expected equal to raw; it does not exercise post-processing",
                    corpus.language
                ),
            ));
        }

        // Apply the real deterministic post-processing layers. English also
        // runs the deterministic tidy/casing cleanup that follows punctuation;
        // neural punctuation output is checked by the ignored real-model corpus
        // tests and recorded in the release evidence.
        let normalized = normalize(language, &case.raw);
        if !words_equivalent(&case.raw, &normalized) {
            reasons.push(GateReason::new(
                "regression_normalization_changed_words",
                None,
                format!(
                    "{} regression case {case_id} changed the word sequence after normalization",
                    corpus.language
                ),
            ));
        }
        let processed = match language {
            Language::En => mg_asr_post::tidy_english(&normalized),
            Language::Fa => normalized.clone(),
        };
        if !words_equivalent(&case.raw, &processed) {
            reasons.push(GateReason::new(
                "regression_pipeline_changed_words",
                None,
                format!(
                    "{} regression case {case_id} changed the word sequence after deterministic post-processing",
                    corpus.language
                ),
            ));
        }
        if !words_equivalent(&case.raw, &case.expected)
            || !words_equivalent(&processed, &case.expected)
        {
            reasons.push(GateReason::new(
                "regression_word_sequence_changed",
                None,
                format!(
                    "{} regression case {case_id} changed the word sequence after normalization/punctuation",
                    corpus.language
                ),
            ));
        }
    }

    if cases == 0 && reasons.is_empty() {
        reasons.push(GateReason::new(
            "regression_corpus_error",
            None,
            format!("{} regression corpus has no cases", corpus.language),
        ));
    }

    let passed = reasons.is_empty();
    RegressionCorpusEvaluation {
        language: corpus.language.clone(),
        path: path_text,
        cases,
        passed,
        reasons,
    }
}

/// Render a gate report as compact machine-readable JSON.
pub fn report_to_json(report: &GateReport) -> Result<String, GateError> {
    serde_json::to_string(report).map_err(|err| GateError::Serialize(err.to_string()))
}
