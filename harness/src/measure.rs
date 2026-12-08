//! Turn repeated oracle runs and one gate run into a measurement or a non-measured verdict.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harness_core::blob::BlobStore;
use harness_core::judge::BaselineStats;
use harness_core::result::{GateResult, Metric, OracleResult, Timing, SCHEMA_VERSION};
use harness_core::Result;
use serde::Deserialize;

use crate::oracle::{self, RawRun};
use crate::spec::Spec;

#[derive(Default)]
pub struct Evidence {
    pub oracle_stdout: Vec<String>,
    pub oracle_stderr: Vec<String>,
    pub gate_stdout: String,
    pub gate_stderr: String,
    pub duration_ms: u64,
}

pub struct Measurement {
    pub result: OracleResult,
    pub evidence: Evidence,
}

pub struct BaselineMeasurement {
    pub metrics: Vec<Metric>,
    pub mad: BTreeMap<String, f64>,
    pub range: BTreeMap<String, f64>,
    pub evidence: Evidence,
}

pub enum Outcome {
    Measured(Measurement),
    Crash { reason: String, evidence: Evidence },
    Invalid { reason: String, evidence: Evidence },
}

pub enum BaselineOutcome {
    Measured(BaselineMeasurement),
    Crash { reason: String, evidence: Evidence },
    Invalid { reason: String, evidence: Evidence },
}

struct Collected {
    metrics: Vec<Metric>,
    mad: BTreeMap<String, f64>,
    range: BTreeMap<String, f64>,
    evidence: Evidence,
}

enum CollectOutcome {
    Done(Collected),
    Crash { reason: String, evidence: Evidence },
    Invalid { reason: String, evidence: Evidence },
}

/// Run the oracle `reps` times and derive each metric's median and MAD.
pub fn baseline(spec: &Spec, work: &Path, blobs: &BlobStore) -> Result<BaselineOutcome> {
    Ok(match collect(spec, work, blobs)? {
        CollectOutcome::Done(collected) => BaselineOutcome::Measured(BaselineMeasurement {
            metrics: collected.metrics,
            mad: collected.mad,
            range: collected.range,
            evidence: collected.evidence,
        }),
        CollectOutcome::Crash { reason, evidence } => BaselineOutcome::Crash { reason, evidence },
        CollectOutcome::Invalid { reason, evidence } => BaselineOutcome::Invalid { reason, evidence },
    })
}

/// The gate entry's result file. The status must be stated; a missing `gate` is not a pass.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateFile {
    schema_version: u32,
    gate: GateResult,
}

/// Where an entry writes its result. Inside `.git` so a leftover never makes the work tree dirty.
fn result_file(work: &Path) -> PathBuf {
    work.join(".git").join("tiny-agent-result.json")
}

/// Run the oracle `reps` times and the gate once.
pub fn measure(spec: &Spec, work: &Path, blobs: &BlobStore) -> Result<Outcome> {
    let collected = match collect(spec, work, blobs)? {
        CollectOutcome::Done(collected) => collected,
        CollectOutcome::Crash { reason, evidence } => return Ok(Outcome::Crash { reason, evidence }),
        CollectOutcome::Invalid { reason, evidence } => {
            return Ok(Outcome::Invalid { reason, evidence });
        }
    };
    let Collected { metrics, mad: _, range: _, mut evidence } = collected;

    let gate_entry = oracle::run_entry(
        &spec.gate.command,
        &spec.gate.env,
        spec.oracle.network,
        spec.gate.timeout_sec,
        work,
        &result_file(work),
    )?;
    let gate_run = gate_entry.run;
    evidence.gate_stdout = blobs.put(&gate_run.stdout)?;
    evidence.gate_stderr = blobs.put(&gate_run.stderr)?;

    if let Some(reason) = execution_failure(&gate_run, "gate", spec.gate.timeout_sec) {
        return Ok(Outcome::Crash { reason, evidence });
    }
    let gate = match gate_result(gate_entry.result.as_deref()) {
        Ok(gate) => gate,
        Err(reason) => return Ok(Outcome::Invalid { reason, evidence }),
    };

    Ok(Outcome::Measured(Measurement {
        result: OracleResult {
            schema_version: SCHEMA_VERSION,
            metrics,
            gate,
            timing: Timing { wall_ms: Some(evidence.duration_ms) },
            artifacts: Vec::new(),
        },
        evidence,
    }))
}

/// The gate decides with exit 0 plus `gate.status` (harness-design.md 8.4). The oracle's own `gate`
/// field is not consulted: the gate entry is the only judge of correctness.
fn gate_result(file: Option<&[u8]>) -> std::result::Result<GateResult, String> {
    let bytes = file.ok_or("gate wrote no result file to LAB_RESULT_FILE")?;
    let parsed: GateFile = serde_json::from_slice(bytes)
        .map_err(|error| format!("gate result file is not a result JSON: {error}"))?;
    if parsed.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported result schemaVersion {} (expected {})",
            parsed.schema_version, SCHEMA_VERSION
        ));
    }
    Ok(parsed.gate)
}

fn collect(spec: &Spec, work: &Path, blobs: &BlobStore) -> Result<CollectOutcome> {
    let mut evidence = Evidence::default();
    let mut samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut shapes: BTreeMap<String, Metric> = BTreeMap::new();

    for _ in 0..spec.objective.reps {
        let entry = oracle::run_entry(
            &spec.oracle.command,
            &spec.oracle.env,
            spec.oracle.network,
            spec.oracle.timeout_sec,
            work,
            &result_file(work),
        )?;
        let run = entry.run;
        evidence.oracle_stdout.push(blobs.put(&run.stdout)?);
        evidence.oracle_stderr.push(blobs.put(&run.stderr)?);
        evidence.duration_ms += run.duration_ms;

        if let Some(reason) = execution_failure(&run, "oracle", spec.oracle.timeout_sec) {
            return Ok(CollectOutcome::Crash { reason, evidence });
        }
        let bytes = match entry.result.as_deref() {
            Some(bytes) => bytes,
            None => {
                return Ok(CollectOutcome::Invalid {
                    reason: "oracle wrote no result file to LAB_RESULT_FILE".into(),
                    evidence,
                });
            }
        };
        let result: OracleResult = match serde_json::from_slice(bytes) {
            Ok(result) => result,
            Err(error) => {
                return Ok(CollectOutcome::Invalid {
                    reason: format!("oracle result file is not a result JSON: {error}"),
                    evidence,
                });
            }
        };
        if let Err(error) = result.validate() {
            return Ok(CollectOutcome::Invalid { reason: error.to_string(), evidence });
        }
        if let Err(reason) = check_metric_shape(spec, &result.metrics, &shapes) {
            return Ok(CollectOutcome::Invalid { reason, evidence });
        }
        for metric in &result.metrics {
            shapes.entry(metric.name.clone()).or_insert_with(|| metric.clone());
            samples.entry(metric.name.clone()).or_default().push(metric.value);
        }
    }

    let mut metrics = Vec::new();
    let mut mad = BTreeMap::new();
    let mut range = BTreeMap::new();
    for (name, values) in &samples {
        let stats = BaselineStats::from_reps(values)
            .ok_or_else(|| harness_core::Error::Runner(format!("metric {name} has no samples")))?;
        if let Some(shape) = shapes.get(name) {
            metrics.push(Metric {
                name: name.clone(),
                value: stats.median,
                unit: shape.unit.clone(),
                direction: shape.direction,
            });
            mad.insert(name.clone(), stats.mad);
            let spread =
                values.iter().cloned().fold(f64::NAN, f64::max) - values.iter().cloned().fold(f64::NAN, f64::min);
            range.insert(name.clone(), spread);
        }
    }
    metrics.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(CollectOutcome::Done(Collected { metrics, mad, range, evidence }))
}

fn execution_failure(run: &RawRun, label: &str, timeout_sec: u64) -> Option<String> {
    if run.timed_out {
        Some(format!("{label} timed out after {timeout_sec}s"))
    } else if run.exit_code != Some(0) {
        Some(format!("{label} exited with {:?}", run.exit_code))
    } else {
        None
    }
}

/// Every repetition must report the same metric set, and the objective must keep its direction.
fn check_metric_shape(
    spec: &Spec,
    metrics: &[Metric],
    previous: &BTreeMap<String, Metric>,
) -> std::result::Result<(), String> {
    let mut seen = BTreeMap::new();
    for metric in metrics {
        if seen.insert(metric.name.clone(), ()).is_some() {
            return Err(format!("duplicate metric {}", metric.name));
        }
        if let Some(shape) = previous.get(&metric.name) {
            if shape.direction != metric.direction {
                return Err(format!("metric {} changed direction", metric.name));
            }
        }
        if previous.is_empty() && metric.name == spec.objective.metric {
            if metric.direction != spec.objective.direction {
                return Err(format!("metric {} direction does not match the spec", metric.name));
            }
        }
    }
    if previous.is_empty() && !seen.contains_key(&spec.objective.metric) {
        return Err(format!("objective metric {} is missing from the oracle output", spec.objective.metric));
    }
    if !previous.is_empty() && seen.len() != previous.len() {
        return Err("metric set changed between repetitions".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::result::GateStatus;
    use std::fs;

    /// Improved metric: the oracle copies it to `LAB_RESULT_FILE`.
    const ORACLE_CMD: &str = "@echo off\r\ncopy /Y result.json \"%LAB_RESULT_FILE%\" >nul\r\n";
    const GATE_FAIL_CMD: &str = concat!(
        "@echo off\r\n",
        "echo {\"schemaVersion\":1,\"gate\":{\"status\":\"fail\",\"failures\":[\"always fails\"]}} > \"%LAB_RESULT_FILE%\"\r\n",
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
}
