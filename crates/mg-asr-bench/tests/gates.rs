use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use mg_asr_bench::gates::{
    GateReport, REQUIRED_REGRESSION_LANGUAGES, REQUIRED_SCENARIO_IDS, THRESHOLDS,
    evaluate_scenario_file, report_to_json,
};
use serde_json::{Value, json};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempWorkspace {
    dir: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mg-asr-gates-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp workspace");
        Self { dir }
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create temp parent");
        }
        fs::write(&path, contents).expect("write temp file");
        path
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn baseline_scenarios(persian_shipped: bool) -> Vec<Value> {
    let file_transcription = |id: &str, lang: &str, postproc: bool| {
        json!({
            "id": id,
            "kind": "file_transcription",
            "platform": "Debian 13 test",
            "session_type": "headless",
            "binary_hash": "sha256:test",
            "settings": {"language": lang, "postproc_enabled": postproc},
            "status": "PASS",
            "metrics": {
                "latency_ms": {"p50": 900.0, "p95": 1000.0},
                "rtf": {"p50": 0.20, "p95": 0.25},
                "rss_mib": 90.0
            },
            "evidence": ["test-evidence"]
        })
    };
    let engine_bench = |id: &str, lang: &str| {
        json!({
            "id": id,
            "kind": "engine_bench",
            "platform": "Debian 13 test",
            "session_type": "headless",
            "binary_hash": "sha256:test",
            "settings": {"language": lang, "threads": 4, "beam": 4},
            "status": "PASS",
            "metrics": {
                "latency_ms": {"p50": 100.0, "p95": 150.0},
                "final_latency_ms": {"p50": 100.0, "p95": 150.0},
                "rtf": {"p50": 0.30, "p95": 0.35},
                "rss_mib": 90.0
            },
            "evidence": ["test-evidence"]
        })
    };
    let desktop = |id: &str, platform: &str, session_type: &str| {
        json!({
            "id": id,
            "kind": "desktop_session",
            "platform": platform,
            "session_type": session_type,
            "binary_hash": "sha256:test",
            "settings": {"installed_package": "mg-asr"},
            "status": "PASS",
            "metrics": {},
            "evidence": ["test-evidence"]
        })
    };
    let manual = |id: &str| {
        json!({
            "id": id,
            "kind": "manual_gate",
            "platform": "Debian 13 test",
            "session_type": "headless",
            "binary_hash": "sha256:test",
            "settings": {"target": id},
            "status": "PASS",
            "metrics": {},
            "evidence": ["test-evidence"]
        })
    };

    let mut scenarios = vec![
        file_transcription("file-en-postproc-on", "en", true),
        file_transcription("file-en-postproc-off", "en", false),
        file_transcription("file-fa-postproc-on", "fa", true),
        engine_bench("stream-en", "en"),
        engine_bench("stream-fa", "fa"),
        json!({
            "id": "long-file-1h",
            "kind": "long_file",
            "platform": "Debian 13 test",
            "session_type": "headless",
            "binary_hash": "sha256:test",
            "settings": {"language": "en", "input": "1-hour synthetic"},
            "status": "PASS",
            "metrics": {
                "input_duration_secs": 3600.0,
                "rss_growth_mib": 63.9
            },
            "evidence": ["test-evidence"]
        }),
        json!({
            "id": "daemon-idle-en-pack",
            "kind": "idle_daemon_en_pack",
            "platform": "Debian 13 test",
            "session_type": "headless",
            "binary_hash": "sha256:test",
            "settings": {"postproc_enabled": true, "english_pack": true},
            "status": "PASS",
            "metrics": {
                "rss_mib": 160.0,
                "idle_cpu_pct": 1.0,
                "idle_cpu_window_secs": 10.0
            },
            "evidence": ["test-evidence"]
        }),
        json!({
            "id": "daemon-idle-postproc-disabled",
            "kind": "idle_daemon_postproc_disabled",
            "platform": "Debian 13 test",
            "session_type": "headless",
            "binary_hash": "sha256:test",
            "settings": {"postproc_enabled": false},
            "status": "PASS",
            "metrics": {
                "rss_mib": 100.0,
                "idle_cpu_pct": 1.0,
                "idle_cpu_window_secs": 10.0
            },
            "evidence": ["test-evidence"]
        }),
        desktop("desktop-gnome-wayland", "GNOME 48 / Debian 13", "wayland"),
        desktop("desktop-gnome-x11", "GNOME 48 / Debian 13", "x11"),
        desktop(
            "desktop-kde-wayland",
            "KDE Plasma 6.3 / Debian 13",
            "wayland",
        ),
        desktop("desktop-kde-x11", "KDE Plasma 6.3 / Debian 13", "x11"),
        manual("clean-install-vm"),
        manual("hardware-bluetooth"),
    ];
    if persian_shipped {
        scenarios.push(json!({
            "id": "persian-async",
            "kind": "persian_async",
            "platform": "Debian 13 test",
            "session_type": "headless",
            "binary_hash": "sha256:test",
            "settings": {"language": "fa", "persian_punctuation": true},
            "status": "PASS",
            "metrics": {
                "latency_ms": {"p50": 100.0, "p95": 2000.0},
                "rss_increase_mib": 512.0
            },
            "evidence": ["test-evidence"]
        }));
    }
    scenarios
}

fn document_json(persian_shipped: bool, scenarios: Vec<Value>) -> Value {
    json!({
        "schema_version": 1,
        "release": "v1.0-test",
        "persian_pack_shipped": persian_shipped,
        "recorded_at": "2026-12-29T00:00:00Z",
        "build": {
            "commit": "test",
            "binary_path": "target/release/mg-asr",
            "binary_sha256": "sha256:test"
        },
        "regression_corpora": [
            {"language": "en", "path": "en.jsonl"},
            {"language": "fa", "path": "fa.jsonl"}
        ],
        "scenarios": scenarios
    })
}

fn baseline_document(persian_shipped: bool) -> Value {
    document_json(persian_shipped, baseline_scenarios(persian_shipped))
}

fn write_corpus(workspace: &TempWorkspace) {
    workspace.write(
        "en.jsonl",
        r#"{"id":"en-1","language":"en","category":"numbers","raw":"the price is forty two dollars","expected":"The price is forty two dollars."}
"#,
    );
    workspace.write(
        "fa.jsonl",
        r#"{"id":"fa-1","language":"fa","category":"zwnj","raw":"می‌روم به کتابخانه","expected":"می‌روم به کتابخانه."}
"#,
    );
}

fn evaluate(workspace: &TempWorkspace, document: &Value) -> GateReport {
    let path = workspace.write(
        "scenario.json",
        &serde_json::to_string_pretty(document).unwrap(),
    );
    evaluate_scenario_file(&path).expect("valid scenario document")
}

fn scenario_mut<'a>(document: &'a mut Value, id: &str) -> &'a mut Value {
    document["scenarios"]
        .as_array_mut()
        .expect("scenarios array")
        .iter_mut()
        .find(|scenario| scenario["id"] == id)
        .unwrap_or_else(|| panic!("missing scenario {id}"))
}

fn reason_codes(report: &GateReport) -> Vec<&str> {
    report
        .reasons
        .iter()
        .map(|reason| reason.code.as_str())
        .collect()
}

fn assert_passes(report: &GateReport) {
    assert!(
        report.pass,
        "expected gate pass, reasons: {:?}",
        report.reasons
    );
    assert!(report.reasons.is_empty(), "reasons: {:?}", report.reasons);
}

fn assert_fails_with(report: &GateReport, expected_code: &str) {
    assert!(!report.pass, "expected gate failure");
    let codes = reason_codes(report);
    assert!(
        codes.contains(&expected_code),
        "expected reason {expected_code}, got {codes:?}"
    );
}

#[test]
fn thresholds_match_plan_exactly() {
    assert_eq!(THRESHOLDS.max_rtf_p95, 0.35);
    assert_eq!(THRESHOLDS.max_final_latency_p95_ms, 300.0);
    assert_eq!(THRESHOLDS.max_idle_rss_en_pack_mib, 160.0);
    assert_eq!(THRESHOLDS.max_idle_rss_postproc_disabled_mib, 100.0);
    assert_eq!(THRESHOLDS.max_idle_cpu_pct, 1.0);
    assert_eq!(THRESHOLDS.idle_cpu_window_secs, 10.0);
    assert_eq!(THRESHOLDS.max_long_file_rss_growth_mib, 64.0);
    assert_eq!(THRESHOLDS.long_file_min_duration_secs, 3600.0);
    assert_eq!(THRESHOLDS.max_persian_async_p95_ms, 2000.0);
    assert_eq!(THRESHOLDS.max_persian_rss_increase_mib, 512.0);
}

#[test]
fn release_checklist_references_matching_threshold_table() {
    let checklist = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/release-checklist.md"),
    )
    .expect("read tools/release-checklist.md");
    let rows = [
        ("max_rtf_p95", THRESHOLDS.max_rtf_p95),
        (
            "max_final_latency_p95_ms",
            THRESHOLDS.max_final_latency_p95_ms,
        ),
        (
            "max_idle_rss_en_pack_mib",
            THRESHOLDS.max_idle_rss_en_pack_mib,
        ),
        (
            "max_idle_rss_postproc_disabled_mib",
            THRESHOLDS.max_idle_rss_postproc_disabled_mib,
        ),
        ("max_idle_cpu_pct", THRESHOLDS.max_idle_cpu_pct),
        ("idle_cpu_window_secs", THRESHOLDS.idle_cpu_window_secs),
        (
            "max_long_file_rss_growth_mib",
            THRESHOLDS.max_long_file_rss_growth_mib,
        ),
        (
            "long_file_min_duration_secs",
            THRESHOLDS.long_file_min_duration_secs,
        ),
        (
            "max_persian_async_p95_ms",
            THRESHOLDS.max_persian_async_p95_ms,
        ),
        (
            "max_persian_rss_increase_mib",
            THRESHOLDS.max_persian_rss_increase_mib,
        ),
    ];
    for (name, value) in rows {
        let expected = format!("| `{name}` | {value} |");
        assert!(
            checklist.contains(&expected),
            "release checklist missing threshold row `{expected}`"
        );
    }
}

#[test]
fn rtf_boundary_035_passes_and_036_fails() {
    let workspace = TempWorkspace::new("rtf");
    write_corpus(&workspace);

    let mut pass_doc = baseline_document(true);
    scenario_mut(&mut pass_doc, "stream-en")["metrics"]["rtf"] = json!({"p50": 0.30, "p95": 0.35});
    assert_passes(&evaluate(&workspace, &pass_doc));

    let mut fail_doc = baseline_document(true);
    scenario_mut(&mut fail_doc, "stream-en")["metrics"]["rtf"] = json!({"p50": 0.30, "p95": 0.36});
    let report = evaluate(&workspace, &fail_doc);
    assert_fails_with(&report, "rtf_exceeds_max");
    assert_eq!(
        report.scenario_results.iter().filter(|s| !s.passed).count(),
        1
    );
}

#[test]
fn final_latency_p95_boundary_300_passes_and_301_fails() {
    let workspace = TempWorkspace::new("latency");
    write_corpus(&workspace);

    let mut pass_doc = baseline_document(true);
    scenario_mut(&mut pass_doc, "stream-fa")["metrics"]["final_latency_ms"] =
        json!({"p50": 200.0, "p95": 300.0});
    scenario_mut(&mut pass_doc, "stream-fa")["metrics"]["latency_ms"] =
        json!({"p50": 200.0, "p95": 300.0});
    assert_passes(&evaluate(&workspace, &pass_doc));

    let mut fail_doc = baseline_document(true);
    scenario_mut(&mut fail_doc, "stream-fa")["metrics"]["final_latency_ms"] =
        json!({"p50": 200.0, "p95": 301.0});
    scenario_mut(&mut fail_doc, "stream-fa")["metrics"]["latency_ms"] =
        json!({"p50": 200.0, "p95": 301.0});
    assert_fails_with(
        &evaluate(&workspace, &fail_doc),
        "final_latency_exceeds_max",
    );
}

#[test]
fn idle_daemon_rss_boundaries_apply_per_mode() {
    let workspace = TempWorkspace::new("rss");
    write_corpus(&workspace);

    let mut en_pass = baseline_document(true);
    scenario_mut(&mut en_pass, "daemon-idle-en-pack")["metrics"]["rss_mib"] = json!(160.0);
    assert_passes(&evaluate(&workspace, &en_pass));

    let mut en_fail = baseline_document(true);
    scenario_mut(&mut en_fail, "daemon-idle-en-pack")["metrics"]["rss_mib"] = json!(160.1);
    assert_fails_with(&evaluate(&workspace, &en_fail), "idle_rss_exceeds_max");

    let mut off_pass = baseline_document(true);
    scenario_mut(&mut off_pass, "daemon-idle-postproc-disabled")["metrics"]["rss_mib"] =
        json!(100.0);
    assert_passes(&evaluate(&workspace, &off_pass));

    let mut off_fail = baseline_document(true);
    scenario_mut(&mut off_fail, "daemon-idle-postproc-disabled")["metrics"]["rss_mib"] =
        json!(100.1);
    assert_fails_with(&evaluate(&workspace, &off_fail), "idle_rss_exceeds_max");

    // The disabled-postprocessing budget is stricter than the English-pack budget.
    let mut crossed = baseline_document(true);
    scenario_mut(&mut crossed, "daemon-idle-postproc-disabled")["metrics"]["rss_mib"] =
        json!(120.0);
    assert_fails_with(&evaluate(&workspace, &crossed), "idle_rss_exceeds_max");
}

#[test]
fn idle_cpu_boundary_and_ten_second_window() {
    let workspace = TempWorkspace::new("cpu");
    write_corpus(&workspace);

    let mut pass_doc = baseline_document(true);
    scenario_mut(&mut pass_doc, "daemon-idle-en-pack")["metrics"]["idle_cpu_pct"] = json!(1.0);
    assert_passes(&evaluate(&workspace, &pass_doc));

    let mut fail_doc = baseline_document(true);
    scenario_mut(&mut fail_doc, "daemon-idle-en-pack")["metrics"]["idle_cpu_pct"] = json!(1.01);
    assert_fails_with(&evaluate(&workspace, &fail_doc), "idle_cpu_exceeds_max");

    let mut short_window = baseline_document(true);
    scenario_mut(&mut short_window, "daemon-idle-en-pack")["metrics"]["idle_cpu_pct"] = json!(0.2);
    scenario_mut(&mut short_window, "daemon-idle-en-pack")["metrics"]["idle_cpu_window_secs"] =
        json!(9.9);
    assert_fails_with(
        &evaluate(&workspace, &short_window),
        "idle_cpu_window_too_short",
    );
}

#[test]
fn long_file_rss_growth_is_strictly_less_than_64_mib_over_one_hour() {
    let workspace = TempWorkspace::new("longfile");
    write_corpus(&workspace);

    let mut pass_doc = baseline_document(true);
    scenario_mut(&mut pass_doc, "long-file-1h")["metrics"]["rss_growth_mib"] = json!(63.99);
    assert_passes(&evaluate(&workspace, &pass_doc));

    let mut boundary_fail = baseline_document(true);
    scenario_mut(&mut boundary_fail, "long-file-1h")["metrics"]["rss_growth_mib"] = json!(64.0);
    assert_fails_with(
        &evaluate(&workspace, &boundary_fail),
        "long_file_rss_growth_exceeds_max",
    );

    let mut short_fail = baseline_document(true);
    scenario_mut(&mut short_fail, "long-file-1h")["metrics"]["input_duration_secs"] = json!(600.0);
    assert_fails_with(
        &evaluate(&workspace, &short_fail),
        "long_file_duration_too_short",
    );
}

#[test]
fn persian_async_gate_is_required_only_when_pack_is_shipped() {
    let workspace = TempWorkspace::new("persian");
    write_corpus(&workspace);

    // Not shipped: no Persian scenario required, baseline with shipped=false passes.
    let not_shipped = baseline_document(false);
    assert_passes(&evaluate(&workspace, &not_shipped));

    // Shipped but missing scenario: overall gate fails cleanly.
    let mut shipped_missing = baseline_document(true);
    shipped_missing["scenarios"]
        .as_array_mut()
        .expect("scenarios array")
        .retain(|scenario| scenario["id"] != "persian-async");
    let report = evaluate(&workspace, &shipped_missing);
    assert_fails_with(&report, "missing_required_scenario");
    assert!(
        report
            .reasons
            .iter()
            .any(|reason| reason.message.contains("persian-async"))
    );

    // Shipped: latency p95 boundary 2000 ms passes, 2001 ms fails.
    let mut latency_pass = baseline_document(true);
    scenario_mut(&mut latency_pass, "persian-async")["metrics"]["latency_ms"] =
        json!({"p50": 100.0, "p95": 2000.0});
    scenario_mut(&mut latency_pass, "persian-async")["metrics"]["rss_increase_mib"] = json!(512.0);
    assert_passes(&evaluate(&workspace, &latency_pass));

    let mut latency_fail = baseline_document(true);
    scenario_mut(&mut latency_fail, "persian-async")["metrics"]["latency_ms"] =
        json!({"p50": 100.0, "p95": 2001.0});
    assert_fails_with(
        &evaluate(&workspace, &latency_fail),
        "persian_async_p95_exceeds_max",
    );

    // Shipped: RSS increase boundary 512 MiB passes, above 512 fails.
    let mut rss_fail = baseline_document(true);
    scenario_mut(&mut rss_fail, "persian-async")["metrics"]["rss_increase_mib"] = json!(512.1);
    assert_fails_with(
        &evaluate(&workspace, &rss_fail),
        "persian_rss_increase_exceeds_max",
    );
}

#[test]
fn regression_corpora_must_be_present_and_keep_words_equivalent() {
    let workspace = TempWorkspace::new("corpus");
    write_corpus(&workspace);

    let pass_doc = baseline_document(true);
    assert_passes(&evaluate(&workspace, &pass_doc));

    // Punctuation/casing differences are allowed.
    workspace.write(
        "fa.jsonl",
        r#"{"id":"fa-2","language":"fa","category":"numbers","raw":"قیمت این کتاب چهل و پنج هزار تومان است","expected":"قیمت این کتاب، چهل و پنج هزار تومان است؟"}
"#,
    );
    assert_passes(&evaluate(&workspace, &pass_doc));

    // A changed word sequence must fail the release gate.
    workspace.write(
        "fa.jsonl",
        r#"{"id":"fa-bad","language":"fa","category":"numbers","raw":"قیمت این کتاب چهل و پنج هزار تومان است","expected":"قیمت این کتاب چهل و شش هزار تومان است."}
"#,
    );
    let report = evaluate(&workspace, &pass_doc);
    assert_fails_with(&report, "regression_word_sequence_changed");
    assert!(
        report
            .reasons
            .iter()
            .any(|reason| reason.message.contains("fa-bad"))
    );

    // Missing one required language corpus also fails.
    let mut missing_corpus = workspace.write(
        "missing.json",
        &serde_json::to_string_pretty(&{
            let mut doc = document_json(true, baseline_scenarios(true));
            doc["regression_corpora"] = json!([{"language": "en", "path": "en.jsonl"}]);
            doc
        })
        .unwrap(),
    );
    let report = evaluate_scenario_file(&missing_corpus).expect("valid shape");
    assert_fails_with(&report, "missing_regression_corpus");
    assert!(
        report
            .reasons
            .iter()
            .any(|reason| reason.message.contains("fa"))
    );

    // Malformed corpus JSON fails cleanly as a gate reason (no panic).
    workspace.write("fa.jsonl", "{not-json}\n");
    missing_corpus = workspace.write(
        "bad-corpus.json",
        &serde_json::to_string_pretty(&pass_doc).unwrap(),
    );
    let report = evaluate_scenario_file(&missing_corpus).expect("scenario shape is valid");
    assert_fails_with(&report, "regression_corpus_error");
}

#[test]
fn missing_required_scenario_fails_overall_gate() {
    let workspace = TempWorkspace::new("missing");
    write_corpus(&workspace);

    for required in REQUIRED_SCENARIO_IDS {
        let mut doc = baseline_document(true);
        doc["scenarios"]
            .as_array_mut()
            .expect("scenarios array")
            .retain(|scenario| scenario["id"] != *required);
        let report = evaluate(&workspace, &doc);
        assert_fails_with(&report, "missing_required_scenario");
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.message.contains(required)),
            "missing {required} should name it in reasons: {:?}",
            report.reasons
        );
    }

    for language in REQUIRED_REGRESSION_LANGUAGES {
        assert!(!language.is_empty());
    }
}

#[test]
fn any_scenario_marked_fail_not_run_or_unknown_fails_gate() {
    let workspace = TempWorkspace::new("status");
    write_corpus(&workspace);

    for (status, expected_code) in [
        ("FAIL", "scenario_failed"),
        ("NOT RUN", "scenario_not_run"),
        ("UNKNOWN", "scenario_unknown"),
    ] {
        let mut doc = baseline_document(true);
        scenario_mut(&mut doc, "desktop-kde-x11")["status"] = json!(status);
        let report = evaluate(&workspace, &doc);
        assert_fails_with(&report, expected_code);
    }

    // Recorded PASS is not trusted when the metrics violate a threshold.
    let mut lied = baseline_document(true);
    scenario_mut(&mut lied, "file-en-postproc-on")["metrics"]["rtf"]["p95"] = json!(0.36);
    assert_fails_with(&evaluate(&workspace, &lied), "rtf_exceeds_max");

    // Passing scenarios must carry evidence paths.
    let mut no_evidence = baseline_document(true);
    scenario_mut(&mut no_evidence, "desktop-gnome-wayland")["evidence"] = json!([]);
    assert_fails_with(&evaluate(&workspace, &no_evidence), "missing_evidence");
}

#[test]
fn missing_metrics_are_reported_as_machine_readable_failures() {
    let workspace = TempWorkspace::new("missing-metrics");
    write_corpus(&workspace);

    let mut doc = baseline_document(true);
    scenario_mut(&mut doc, "stream-en")["metrics"] = json!({});
    let report = evaluate(&workspace, &doc);
    assert_fails_with(&report, "missing_metric");
    assert!(
        report
            .scenario_results
            .iter()
            .find(|scenario| scenario.id == "stream-en")
            .is_some_and(|scenario| !scenario.passed)
    );
}

#[test]
fn malformed_json_and_invalid_shape_return_clean_errors() {
    let workspace = TempWorkspace::new("shape");
    write_corpus(&workspace);

    let malformed = workspace.write("malformed.json", "{ not valid json");
    let err = evaluate_scenario_file(&malformed).expect_err("malformed JSON must error");
    assert!(!err.to_string().is_empty());

    // Missing required top-level field.
    let mut missing_field = baseline_document(true);
    missing_field
        .as_object_mut()
        .expect("object")
        .remove("regression_corpora");
    let path = workspace.write(
        "missing-field.json",
        &serde_json::to_string(&missing_field).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("missing field must error");
    assert!(err.to_string().contains("regression_corpora"), "{err}");

    // Unsupported schema version.
    let mut bad_version = baseline_document(true);
    bad_version["schema_version"] = json!(2);
    let path = workspace.write(
        "bad-version.json",
        &serde_json::to_string(&bad_version).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("bad schema version must error");
    assert!(err.to_string().contains("schema_version"), "{err}");

    // Duplicate scenario id.
    let mut duplicate = baseline_document(true);
    let dup = duplicate["scenarios"][0].clone();
    duplicate["scenarios"]
        .as_array_mut()
        .expect("array")
        .push(dup);
    let path = workspace.write(
        "duplicate.json",
        &serde_json::to_string(&duplicate).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("duplicate id must error");
    assert!(err.to_string().contains("duplicate"), "{err}");

    // Missing required scenario fields / wrong settings shape.
    let mut bad_scenario = baseline_document(true);
    scenario_mut(&mut bad_scenario, "stream-en")["settings"] = json!("not-an-object");
    let path = workspace.write(
        "bad-settings.json",
        &serde_json::to_string(&bad_scenario).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("bad settings shape must error");
    assert!(err.to_string().contains("settings"), "{err}");

    let mut missing_platform = baseline_document(true);
    missing_platform["scenarios"][0]
        .as_object_mut()
        .expect("object")
        .remove("platform");
    let path = workspace.write(
        "missing-platform.json",
        &serde_json::to_string(&missing_platform).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("missing platform must error");
    assert!(err.to_string().contains("platform"), "{err}");

    // Invalid status value.
    let mut bad_status = baseline_document(true);
    scenario_mut(&mut bad_status, "stream-en")["status"] = json!("MAYBE");
    let path = workspace.write(
        "bad-status.json",
        &serde_json::to_string(&bad_status).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("bad status must error");
    let message = err.to_string();
    assert!(
        message.contains("MAYBE") || message.contains("NOT RUN"),
        "{message}"
    );
}

#[test]
fn gates_cli_emits_machine_readable_report_and_exit_codes() {
    let workspace = TempWorkspace::new("cli");
    write_corpus(&workspace);
    let pass_path = workspace.write(
        "pass.json",
        &serde_json::to_string_pretty(&baseline_document(true)).unwrap(),
    );

    let output = Command::new(env!("CARGO_BIN_EXE_mg-asr-bench"))
        .args(["gates", "--scenario", pass_path.to_str().unwrap()])
        .output()
        .expect("run gates command");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("machine-readable JSON");
    assert_eq!(report["pass"], json!(true));
    assert_eq!(report["reasons"], json!([]));

    let mut fail_doc = baseline_document(true);
    scenario_mut(&mut fail_doc, "desktop-kde-x11")["status"] = json!("NOT RUN");
    let fail_path = workspace.write(
        "fail.json",
        &serde_json::to_string_pretty(&fail_doc).unwrap(),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_mg-asr-bench"))
        .args(["gates", "--scenario", fail_path.to_str().unwrap()])
        .output()
        .expect("run gates command");
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).expect("machine-readable JSON");
    assert_eq!(report["pass"], json!(false));
    assert!(
        report["reasons"]
            .as_array()
            .expect("reasons array")
            .iter()
            .any(|reason| reason["code"] == "scenario_not_run")
    );

    let malformed = workspace.write("cli-malformed.json", "{");
    let output = Command::new(env!("CARGO_BIN_EXE_mg-asr-bench"))
        .args(["gates", "--scenario", malformed.to_str().unwrap()])
        .output()
        .expect("run gates command");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        !output.stderr.is_empty(),
        "malformed input should report a diagnostic on stderr"
    );
}

#[test]
fn unknown_scenario_ids_and_duplicate_corpus_languages_are_shape_errors() {
    let workspace = TempWorkspace::new("unknown-shape");
    write_corpus(&workspace);

    let mut unknown = baseline_document(true);
    unknown["scenarios"]
        .as_array_mut()
        .expect("scenarios array")
        .push(json!({
            "id": "desktop-typo-cell",
            "kind": "desktop_session",
            "platform": "GNOME 48 / Debian 13",
            "session_type": "wayland",
            "binary_hash": "sha256:test",
            "settings": {"installed_package": "mg-asr"},
            "status": "PASS",
            "metrics": {},
            "evidence": ["test-evidence"]
        }));
    let path = workspace.write("unknown-id.json", &serde_json::to_string(&unknown).unwrap());
    let err = evaluate_scenario_file(&path).expect_err("unknown scenario id must error");
    assert!(err.to_string().contains("unknown id"), "{err}");

    let mut duplicate_corpus = baseline_document(true);
    duplicate_corpus["regression_corpora"]
        .as_array_mut()
        .expect("corpora array")
        .push(json!({"language": "en", "path": "en-2.jsonl"}));
    let path = workspace.write(
        "duplicate-corpus.json",
        &serde_json::to_string(&duplicate_corpus).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("duplicate corpus language must error");
    assert!(err.to_string().contains("duplicate"), "{err}");

    let mut unsupported_corpus = baseline_document(true);
    unsupported_corpus["regression_corpora"][0]["language"] = json!("de");
    let path = workspace.write(
        "unsupported-corpus.json",
        &serde_json::to_string(&unsupported_corpus).unwrap(),
    );
    let err = evaluate_scenario_file(&path).expect_err("unsupported corpus language must error");
    assert!(err.to_string().contains("unsupported"), "{err}");
}

#[test]
fn regression_corpus_rejects_bad_lines_and_missing_files() {
    let workspace = TempWorkspace::new("corpus-shape");
    let pass_doc = baseline_document(true);

    // Missing corpus file -> gate reason, not panic.
    let missing = workspace.write(
        "missing-corpus.json",
        &serde_json::to_string(&pass_doc).unwrap(),
    );
    let report = evaluate_scenario_file(&missing).expect("shape valid");
    assert_fails_with(&report, "regression_corpus_error");

    // Missing id/language, language mismatch, empty raw/expected, duplicate id.
    workspace.write(
        "en.jsonl",
        &[
            r#"{"language":"en","raw":"hello","expected":"Hello."}"#,
            r#"{"id":"en-2","language":"fa","raw":"hello","expected":"Hello."}"#,
            r#"{"id":"en-3","language":"en","raw":"","expected":"Hello."}"#,
            r#"{"id":"en-4","language":"en","raw":"hello","expected":"Hello."}"#,
            r#"{"id":"en-4","language":"en","raw":"hello","expected":"Hello."}"#,
        ]
        .join("\n"),
    );
    workspace.write(
        "fa.jsonl",
        r#"{"id":"fa-1","language":"fa","raw":"سلام دنیا","expected":"سلام دنیا."}"#,
    );
    let report = evaluate(&workspace, &pass_doc);
    assert_fails_with(&report, "regression_corpus_error");
    let messages: Vec<&str> = report
        .reasons
        .iter()
        .map(|reason| reason.message.as_str())
        .collect();
    assert!(
        messages.iter().any(|m| m.contains("missing id")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("has language 'fa'")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("empty raw or expected")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("duplicate case id")),
        "{messages:?}"
    );
}

#[test]
fn regression_gate_runs_actual_normalization_and_rejects_unchanged_evidence() {
    let workspace = TempWorkspace::new("corpus-pipeline");
    let pass_doc = baseline_document(true);
    workspace.write(
        "en.jsonl",
        r#"{"id":"en-1","language":"en","raw":"hello world","expected":"Hello world."}"#,
    );

    // Raw/expected are word-equivalent under the static check, but the real
    // Persian normalization layer unifies Arabic kaf to Persian keheh. The gate
    // must detect that pipeline execution changed the word sequence.
    workspace.write(
        "fa.jsonl",
        r#"{"id":"fa-1","language":"fa","raw":"كتاب","expected":"كتاب."}"#,
    );
    let report = evaluate(&workspace, &pass_doc);
    assert_fails_with(&report, "regression_normalization_changed_words");
    assert_fails_with(&report, "regression_word_sequence_changed");

    // expected == raw is not accepted as evidence that post-processing ran.
    workspace.write(
        "fa.jsonl",
        r#"{"id":"fa-1","language":"fa","raw":"سلام دنیا","expected":"سلام دنیا"}"#,
    );
    let report = evaluate(&workspace, &pass_doc);
    assert_fails_with(&report, "regression_case_unchanged");
}

#[test]
fn invalid_metric_values_fail_cleanly() {
    let workspace = TempWorkspace::new("invalid-metrics");
    write_corpus(&workspace);

    let mut negative = baseline_document(true);
    scenario_mut(&mut negative, "stream-en")["metrics"]["rtf"] = json!({"p50": -0.1, "p95": 0.2});
    assert_fails_with(&evaluate(&workspace, &negative), "invalid_metric");

    let mut reversed = baseline_document(true);
    scenario_mut(&mut reversed, "stream-en")["metrics"]["final_latency_ms"] =
        json!({"p50": 400.0, "p95": 300.0});
    assert_fails_with(&evaluate(&workspace, &reversed), "invalid_metric");

    let baseline = baseline_document(true);
    let raw = serde_json::to_string(&baseline).unwrap();
    let non_finite_raw = raw.replace("\"p95\":0.35", "\"p95\":1e999");
    assert_ne!(raw, non_finite_raw, "non-finite replacement must apply");
    // Parse/validation of non-finite JSON must never pass the gate.
    let path = workspace.write("non-finite.json", &non_finite_raw);
    match evaluate_scenario_file(&path) {
        Ok(report) => assert_fails_with(&report, "invalid_metric"),
        Err(err) => assert!(!err.to_string().is_empty()),
    }
}

#[test]
fn gate_report_does_not_echo_settings_notes_or_corpus_text() {
    let workspace = TempWorkspace::new("report-privacy");
    let sentinel = "GATE_REPORT_PRIVATE_SENTINEL_42B7";
    workspace.write(
        "en.jsonl",
        &format!(
            "{{\"id\":\"en-1\",\"language\":\"en\",\"raw\":\"hello {sentinel}\",\"expected\":\"Hello {sentinel}.\"}}\n"
        ),
    );
    workspace.write(
        "fa.jsonl",
        r#"{"id":"fa-1","language":"fa","raw":"سلام دنیا","expected":"سلام دنیا."}"#,
    );

    let mut doc = baseline_document(true);
    scenario_mut(&mut doc, "stream-en")["settings"]["note"] = json!(sentinel);
    scenario_mut(&mut doc, "stream-en")["notes"] = json!(sentinel);
    let report = evaluate(&workspace, &doc);
    assert_passes(&report);
    let json = report_to_json(&report).expect("report json");
    assert!(
        !json.contains(sentinel),
        "gate report echoed settings/notes/corpus text: {json}"
    );
}
