use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use harness_core::blob::BlobStore;
use harness_core::judge::BaselineStats;
use harness_core::result::{GateCheckResult, GateResult, GateStatus, Metric, OracleResult, Timing, SCHEMA_VERSION};
use harness_core::Result;
use serde::Deserialize;
use crate::oracle::{self, RawRun};
use crate::spec::Spec;
#[derive(Default)]
pub struct Evidence { pub oracle_stdout: Vec<String>,     pub oracle_stderr: Vec<String>,     pub gate_stdout: String,
    pub gate_stderr: String,     pub duration_ms: u64, }
pub struct Measurement { pub result: OracleResult,     pub evidence: Evidence, }
pub struct BaselineMeasurement {
    pub metrics: Vec<Metric>,     pub mad: BTreeMap<String, f64>,     pub range: BTreeMap<String, f64>,
    pub evidence: Evidence,     pub oracle_result: Option<Vec<u8>>, }
pub enum Outcome { Measured(Measurement),     Crash { reason: String, evidence: Evidence },
    Invalid { reason: String, evidence: Evidence }, }
pub enum BaselineOutcome { Measured(BaselineMeasurement),     Crash { reason: String, evidence: Evidence },
    Invalid { reason: String, evidence: Evidence }, }
struct Collected { metrics: Vec<Metric>,     mad: BTreeMap<String, f64>,     range: BTreeMap<String, f64>,
    evidence: Evidence,     oracle_result: Option<Vec<u8>>, }
enum CollectOutcome { Done(Collected),     Crash { reason: String, evidence: Evidence },
    Invalid { reason: String, evidence: Evidence }, }
const MEASURE_BUDGET_SECS: f64 = 6.0;
pub fn baseline(spec: &Spec, work: &Path, blobs: &BlobStore) -> Result<BaselineOutcome> {
    Ok(match collect(spec, work, blobs)? {
        CollectOutcome::Done(collected) => BaselineOutcome::Measured(BaselineMeasurement {
            metrics: collected.metrics,             mad: collected.mad,             range: collected.range,
            evidence: collected.evidence,             oracle_result: collected.oracle_result,         }),
        CollectOutcome::Crash { reason, evidence } => BaselineOutcome::Crash { reason, evidence },
        CollectOutcome::Invalid { reason, evidence } => BaselineOutcome::Invalid { reason, evidence },     }) }
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateFile { schema_version: u32,     gate: GateResult, }
fn result_file(work: &Path) -> PathBuf { work.join(".git").join("tiny-agent-result.json") }
pub enum GateOutcome { Pass(GateResult, Evidence), Crash { reason: String, evidence: Evidence }, Invalid { reason: String, evidence: Evidence }, }
pub fn gate_outcome(spec: &Spec, work: &Path, blobs: &BlobStore, oracle_result: Option<&[u8]>) -> Result<GateOutcome> {
    let mut evidence = Evidence::default();
    let gate = if spec.gate.checks.is_empty() {
        let entry = oracle::run_entry(             &spec.gate.command,             &spec.gate.env,
            spec.oracle.network,             spec.gate.timeout_sec,             work,             &result_file(work),
            oracle_result,         )?;
        let run = entry.run;
        evidence.gate_stdout = blobs.put(&run.stdout)?;
        evidence.gate_stderr = blobs.put(&run.stderr)?;
        if let Some(reason) = execution_failure(&run, "gate", spec.gate.timeout_sec) {
            return Ok(GateOutcome::Crash { reason, evidence }); }
        match gate_result(entry.result.as_deref()) {
            Ok(gate) => gate,             Err(reason) => return Ok(GateOutcome::Invalid { reason, evidence }),         }
    } else {
        let mut all_stdout = String::new();
        let mut all_stderr = String::new();
        let mut failures: Vec<String> = Vec::new();
        let mut checks: Vec<GateCheckResult> = Vec::new();
        for check in &spec.gate.checks {
            let entry = oracle::run_entry(                 &check.command,                 &check.env,
                spec.oracle.network,                 check.timeout_sec,                 work,                 &result_file(work),
                oracle_result,             )?;
            let run = entry.run;
            all_stdout.push_str(&format!("=== {} ===\n", check.name));
            all_stdout.push_str(&String::from_utf8_lossy(&run.stdout));
            all_stdout.push('\n');
            all_stderr.push_str(&format!("=== {} ===\n", check.name));
            all_stderr.push_str(&String::from_utf8_lossy(&run.stderr));
            all_stderr.push('\n');
            if let Some(reason) = execution_failure(&run, &format!("gate check {}", check.name), check.timeout_sec) {
                return Ok(GateOutcome::Crash { reason, evidence }); }
            let result = match gate_result(entry.result.as_deref()) {
                Ok(result) => result,                 Err(reason) => {
                    return Ok(GateOutcome::Invalid { reason: format!("{}: {reason}", check.name), evidence });                 }             };
            for failure in &result.failures { failures.push(format!("{}: {failure}", check.name)); }
            checks.push(GateCheckResult { name: check.name.clone(), status: result.status, failures: result.failures.clone() }); }
        evidence.gate_stdout = blobs.put(all_stdout.as_bytes())?;
        evidence.gate_stderr = blobs.put(all_stderr.as_bytes())?;
        let status = if checks.iter().all(|check| check.status == GateStatus::Pass) { GateStatus::Pass } else { GateStatus::Fail };
        GateResult { status, failures, checks: Some(checks) }     };
    Ok(GateOutcome::Pass(gate, evidence)) }
pub fn measure(spec: &Spec, work: &Path, blobs: &BlobStore) -> Result<Outcome> {
    let collected = match collect(spec, work, blobs)? { CollectOutcome::Done(collected) => collected,
        CollectOutcome::Crash { reason, evidence } => return Ok(Outcome::Crash { reason, evidence }),
        CollectOutcome::Invalid { reason, evidence } => { return Ok(Outcome::Invalid { reason, evidence }); } };
    let Collected { metrics, mad: _, range: _, mut evidence, oracle_result } = collected;
    let gate = match gate_outcome(spec, work, blobs, oracle_result.as_deref())? {
        GateOutcome::Pass(gate, gate_evidence) => {
            evidence.gate_stdout = gate_evidence.gate_stdout;
            evidence.gate_stderr = gate_evidence.gate_stderr;
            gate         }
        GateOutcome::Crash { reason, evidence: gate_evidence } => {
            evidence.gate_stdout = gate_evidence.gate_stdout;
            evidence.gate_stderr = gate_evidence.gate_stderr;
            return Ok(Outcome::Crash { reason, evidence });         }
        GateOutcome::Invalid { reason, evidence: gate_evidence } => {
            evidence.gate_stdout = gate_evidence.gate_stdout;
            evidence.gate_stderr = gate_evidence.gate_stderr;
            return Ok(Outcome::Invalid { reason, evidence });         }     };
    Ok(Outcome::Measured(Measurement { result: OracleResult {
            schema_version: SCHEMA_VERSION,             metrics,             gate,
            timing: Timing { wall_ms: Some(evidence.duration_ms) },             artifacts: Vec::new(),
        },         evidence,     })) }
fn gate_result(file: Option<&[u8]>) -> std::result::Result<GateResult, String> {
    let bytes = file.ok_or("gate wrote no result file to LAB_RESULT_FILE")?;
    let parsed: GateFile = serde_json::from_slice(bytes)
        .map_err(|error| format!("gate result file is not a result JSON: {error}"))?;
    if parsed.schema_version != SCHEMA_VERSION { return Err(format!(
            "unsupported result schemaVersion {} (expected {})", parsed.schema_version, SCHEMA_VERSION )); }
    Ok(parsed.gate) }
fn collect(spec: &Spec, work: &Path, blobs: &BlobStore) -> Result<CollectOutcome> {
    let mut evidence = Evidence::default();
    let mut oracle_result: Option<Vec<u8>> = None;
    let mut samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut shapes: BTreeMap<String, Metric> = BTreeMap::new();
    let mut spent_ms: u64 = 0;
    let mut last_ms: u64 = 0;
    for index in 0..spec.objective.reps {
        if index > 0 && (spent_ms + last_ms) as f64 / 1000.0 > MEASURE_BUDGET_SECS { break; }
        let entry = oracle::run_entry(             &spec.oracle.command,             &spec.oracle.env,
            spec.oracle.network,             spec.oracle.timeout_sec,             work, &result_file(work), None         )?;
        let run = entry.run;
        last_ms = run.duration_ms;
        spent_ms += run.duration_ms;
        evidence.oracle_stdout.push(blobs.put(&run.stdout)?);
        evidence.oracle_stderr.push(blobs.put(&run.stderr)?);
        evidence.duration_ms += run.duration_ms;
        if let Some(reason) = execution_failure(&run, "oracle", spec.oracle.timeout_sec) {
            return Ok(CollectOutcome::Crash { reason, evidence }); }
        let bytes = match entry.result.as_deref() { Some(bytes) => bytes,             None => {
                return Ok(CollectOutcome::Invalid { reason: "oracle wrote no result file to LAB_RESULT_FILE".into(),
                    evidence,                 }); } };
        oracle_result = Some(bytes.to_vec());
        let result: OracleResult = match serde_json::from_slice(bytes) {
            Ok(result) => result,             Err(error) => { return Ok(CollectOutcome::Invalid {
                    reason: format!("oracle result file is not a result JSON: {error}"), evidence,                 }); }
        };
        if let Err(error) = result.validate() {
            return Ok(CollectOutcome::Invalid { reason: error.to_string(), evidence }); }
        if let Err(reason) = check_metric_shape(spec, &result.metrics, &shapes) {
            return Ok(CollectOutcome::Invalid { reason, evidence }); }
        for metric in &result.metrics { shapes.entry(metric.name.clone()).or_insert_with(|| metric.clone());
            samples.entry(metric.name.clone()).or_default().push(metric.value); } }
    let mut metrics = Vec::new();
    let mut mad = BTreeMap::new();
    let mut range = BTreeMap::new();
    for (name, values) in &samples { let stats = BaselineStats::from_reps(values)
            .ok_or_else(|| harness_core::Error::Runner(format!("metric {name} has no samples")))?;
        if let Some(shape) = shapes.get(name) { metrics.push(Metric {
                name: name.clone(),                 value: stats.median,
                unit: shape.unit.clone(),                 direction: shape.direction,             });
            mad.insert(name.clone(), stats.mad);
            let spread =
                values.iter().cloned().fold(f64::NAN, f64::max) - values.iter().cloned().fold(f64::NAN, f64::min);
            range.insert(name.clone(), spread); } }
    metrics.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(CollectOutcome::Done(Collected { metrics, mad, range, evidence, oracle_result })) }
fn execution_failure(run: &RawRun, label: &str, timeout_sec: u64) -> Option<String> { if run.timed_out {
        Some(format!("{label} timed out after {timeout_sec}s")) } else if run.exit_code != Some(0) {
        Some(format!("{label} exited with {:?}", run.exit_code)) } else { None } }
fn check_metric_shape(     spec: &Spec,     metrics: &[Metric],     previous: &BTreeMap<String, Metric>,
) -> std::result::Result<(), String> { let mut seen = BTreeMap::new();
    for metric in metrics { if seen.insert(metric.name.clone(), ()).is_some() {
            return Err(format!("duplicate metric {}", metric.name)); }
        if let Some(shape) = previous.get(&metric.name) { if shape.direction != metric.direction {
                return Err(format!("metric {} changed direction", metric.name)); } }
        if previous.is_empty() && metric.name == spec.objective.metric {
            if metric.direction != spec.objective.direction {
                return Err(format!("metric {} direction does not match the spec", metric.name)); } } }
    if previous.is_empty() && !seen.contains_key(&spec.objective.metric) {
        return Err(format!("objective metric {} is missing from the oracle output", spec.objective.metric)); }
    if !previous.is_empty() && seen.len() != previous.len() {
        return Err("metric set changed between repetitions".into()); }
    Ok(()) }
pub fn bytes_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(TAIL_LINES);
    let tail: Vec<String> = lines[start..].iter().map(|line| {
        let mut shown: String = line.chars().take(TAIL_WIDTH).collect();
        if line.chars().count() > TAIL_WIDTH { shown.push('…'); }
        shown }).collect();
    if tail.is_empty() { "no stderr captured".into() } else { tail.join(" | ") } }
pub fn crash_tail(blobs: &BlobStore, evidence: &Evidence) -> String {
    let mut text = String::new();
    for digest in &evidence.oracle_stderr {
        if let Ok(bytes) = blobs.get(digest) { text.push_str(&String::from_utf8_lossy(&bytes)); text.push('\n'); } }
    if let Ok(bytes) = blobs.get(&evidence.gate_stderr) { text.push_str(&String::from_utf8_lossy(&bytes)); }
    bytes_tail(text.as_bytes()) }
const TAIL_LINES: usize = 8;
const TAIL_WIDTH: usize = 300;
#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::result::GateStatus;
    use std::fs;

    const ORACLE_CMD: &str = "@echo off\r\ncopy /Y result.json \"%LAB_RESULT_FILE%\" >nul\r\n";
    const GATE_FAIL_CMD: &str = concat!(
        "@echo off\r\n",
        "echo {\"schemaVersion\":1,\"gate\":{\"status\":\"fail\",\"failures\":[\"always fails\"]}} > \"%LAB_RESULT_FILE%\"\r\n",
        "exit /b 0\r\n"
    );
    const GATE_PASS_CMD: &str = concat!(
        "@echo off\r\n",
        "echo {\"schemaVersion\":1,\"gate\":{\"status\":\"pass\",\"failures\":[]}} > \"%LAB_RESULT_FILE%\"\r\n",
        "exit /b 0\r\n"
    );
    const GATE_SILENT_CMD: &str =
        "@echo off\r\necho {\"schemaVersion\":1} > \"%LAB_RESULT_FILE%\"\r\nexit /b 0\r\n";

    fn work_dir() -> PathBuf {
        let work = std::env::temp_dir().join(format!("harness-measure-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(work.join(".git")).unwrap();
        fs::write(
            work.join("result.json"),
            r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":50.0,"direction":"lower"}]}"#,
        )
        .unwrap();
        for (name, body) in [
            ("oracle.cmd", ORACLE_CMD),
            ("gate-fail.cmd", GATE_FAIL_CMD),
            ("gate-pass.cmd", GATE_PASS_CMD),
            ("gate-silent.cmd", GATE_SILENT_CMD),
        ] {
            fs::write(work.join(name), body).unwrap();
        }
        work
    }

    fn spec(oracle_command: &[&str], gate_command: &[&str]) -> Spec {
        let argv =
            |values: &[&str]| -> Vec<String> { values.iter().map(|value| value.to_string()).collect() };
        serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "generation": {
                "class": "tune",
                "baseCommit": "unused",
                "budget": { "maxIterations": 10, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
                "scope": { "universe": ["result.json"], "current": ["result.json"] }
            },
            "objective": {
                "metric": "ms", "direction": "lower", "reps": 3,
                "minEffect": 0.02, "maxRelativeSpread": 0.1
            },
            "oracle": {
                "command": argv(oracle_command), "timeoutSec": 10, "network": "offline",
                "modelState": "unloaded"
            },
            "gate": { "command": argv(gate_command), "timeoutSec": 10 }
        }))
        .unwrap()
    }

    fn measure_in(oracle_command: &[&str], gate_command: &[&str]) -> Result<Outcome> {
        let work = work_dir();
        let outcome =
            measure(&spec(oracle_command, gate_command), &work, &BlobStore::new(work.join("blobs")));
        assert!(!result_file(&work).exists(), "result file must not linger");
        fs::remove_dir_all(&work).unwrap();
        outcome
    }

    const ORACLE: &[&str] = &["cmd", "/D", "/Q", "/C", "oracle.cmd"];

    #[test]
    fn gate_status_fail_is_measured_not_crashed() {
        let outcome = measure_in(ORACLE, &["cmd", "/D", "/Q", "/C", "gate-fail.cmd"]).unwrap();
        let Outcome::Measured(measurement) = outcome else {
            panic!("expected a measurement");
        };
        assert_eq!(measurement.result.gate.status, GateStatus::Fail);
        assert_eq!(measurement.result.gate.failures, ["always fails"]);
    }

    fn spec_with_checks(oracle_command: &[&str], checks: serde_json::Value) -> Spec {
        let argv =
            |values: &[&str]| -> Vec<String> { values.iter().map(|value| value.to_string()).collect() };
        serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "generation": {
                "class": "tune",
                "baseCommit": "unused",
                "budget": { "maxIterations": 10, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
                "scope": { "universe": ["result.json"], "current": ["result.json"] }
            },
            "objective": {
                "metric": "ms", "direction": "lower", "reps": 3,
                "minEffect": 0.02, "maxRelativeSpread": 0.1
            },
            "oracle": {
                "command": argv(oracle_command), "timeoutSec": 10, "network": "offline",
                "modelState": "unloaded"
            },
            "gate": { "checks": checks }
        }))
        .unwrap()
    }

    fn measure_checks(checks: serde_json::Value) -> (Outcome, PathBuf) {
        let work = work_dir();
        let outcome = measure(&spec_with_checks(ORACLE, checks), &work, &BlobStore::new(work.join("blobs"))).unwrap();
        (outcome, work)
    }

    #[test]
    fn split_gate_passes_when_every_check_passes() {
        let checks = serde_json::json!([
            { "name": "marker", "command": ["cmd", "/D", "/Q", "/C", "gate-pass.cmd"], "timeoutSec": 10 },
            { "name": "regress", "command": ["cmd", "/D", "/Q", "/C", "gate-pass.cmd"], "timeoutSec": 10 }]);
        let (outcome, work) = measure_checks(checks);
        let Outcome::Measured(measurement) = outcome else {
            panic!("expected a measurement");
        };
        fs::remove_dir_all(&work).unwrap();
        assert_eq!(measurement.result.gate.status, GateStatus::Pass);
        assert_eq!(measurement.result.gate.failures, Vec::<String>::new());
        let checks = measurement.result.gate.checks.unwrap();
        assert_eq!(checks.len(), 2);
        assert!(checks.iter().all(|check| check.status == GateStatus::Pass));
    }

    #[test]
    fn split_gate_fails_with_the_failing_check_named() {
        let checks = serde_json::json!([
            { "name": "marker", "command": ["cmd", "/D", "/Q", "/C", "gate-pass.cmd"], "timeoutSec": 10 },
            { "name": "regress", "command": ["cmd", "/D", "/Q", "/C", "gate-fail.cmd"], "timeoutSec": 10 }]);
        let (outcome, work) = measure_checks(checks);
        let Outcome::Measured(measurement) = outcome else {
            panic!("expected a measurement");
        };
        fs::remove_dir_all(&work).unwrap();
        assert_eq!(measurement.result.gate.status, GateStatus::Fail);
        assert_eq!(measurement.result.gate.failures, ["regress: always fails"]);
        let checks = measurement.result.gate.checks.unwrap();
        assert_eq!(checks[0].name, "marker");
        assert_eq!(checks[1].status, GateStatus::Fail);
    }

    #[test]
    fn gate_nonzero_exit_is_a_crash() {
        let outcome = measure_in(ORACLE, &["cmd", "/D", "/Q", "/C", "exit", "3"]).unwrap();
        let Outcome::Crash { reason, .. } = outcome else {
            panic!("expected a crash");
        };
        assert_eq!(reason, "gate exited with Some(3)");
    }

    #[test]
    fn gate_without_a_stated_status_is_invalid() {
        let outcome = measure_in(ORACLE, &["cmd", "/D", "/Q", "/C", "gate-silent.cmd"]).unwrap();
        let Outcome::Invalid { reason, .. } = outcome else {
            panic!("expected an invalid verdict");
        };
        assert!(reason.contains("missing field `gate`"), "{reason}");
    }

    #[test]
    fn oracle_stdout_is_evidence_only() {
        let outcome = measure_in(
            &["cmd", "/D", "/Q", "/C", "type", "result.json"],
            &["cmd", "/D", "/Q", "/C", "exit", "0"],
        )
        .unwrap();
        let Outcome::Invalid { reason, .. } = outcome else {
            panic!("expected an invalid verdict");
        };
        assert_eq!(reason, "oracle wrote no result file to LAB_RESULT_FILE");
    }

    #[test]
    fn the_tail_keeps_the_last_lines_and_caps_each_width() {
        let mut bytes = Vec::new();
        for i in 0..12 { bytes.extend_from_slice(format!("line {i}\n").as_bytes()); }
        bytes.extend_from_slice(format!("boom {}\n", "x".repeat(400)).as_bytes());
        bytes.extend_from_slice(b"\n\n");
        let tail = bytes_tail(&bytes);
        assert!(tail.starts_with("line 5 | "), "{tail}");
        assert!(tail.ends_with('…'), "{tail}");
        assert!(tail.contains("line 11"), "{tail}");
        assert_eq!(bytes_tail(b"  \n\t\n"), "no stderr captured");
        assert_eq!(bytes_tail(b"only"), "only"); }

    #[test]
    fn the_crash_tail_reads_the_evidence_blobs_back() {
        let dir = std::env::temp_dir().join(format!("harness-tail-{}", uuid::Uuid::new_v4()));
        let blobs = BlobStore::new(&dir);
        let mut evidence = Evidence::default();
        let mut early = String::new();
        for i in 0..12 { early.push_str(&format!("early {i}\n")); }
        evidence.oracle_stderr.push(blobs.put(early.as_bytes()).unwrap());
        evidence.oracle_stderr.push(blobs.put(b"late boom\nTraceback:\n  boom\n").unwrap());
        let tail = crash_tail(&blobs, &evidence);
        assert!(tail.contains("late boom"), "{tail}");
        assert!(tail.contains("boom"), "{tail}");
        assert!(!tail.contains("early 0"), "{tail}");
        let empty = Evidence::default();
        assert_eq!(crash_tail(&blobs, &empty), "no stderr captured");
        std::fs::remove_dir_all(&dir).unwrap(); }
}
