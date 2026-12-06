//! Turn repeated oracle runs and one gate run into a measurement or a non-measured verdict.

use std::collections::BTreeMap;
use std::path::Path;

use harness_core::blob::BlobStore;
use harness_core::judge::BaselineStats;
use harness_core::result::{
    GateResult, GateStatus, Metric, OracleResult, Timing, SCHEMA_VERSION,
};
use harness_core::Result;

use crate::job::Limits;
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
            evidence: collected.evidence,
        }),
        CollectOutcome::Crash { reason, evidence } => BaselineOutcome::Crash { reason, evidence },
        CollectOutcome::Invalid { reason, evidence } => {
            BaselineOutcome::Invalid { reason, evidence }
        }
    })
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
    let Collected {
        metrics,
        mad: _,
        mut evidence,
    } = collected;

    let gate_run = oracle::execute(
        &spec.gate.command,
        work,
        &spec.gate.env,
        spec.oracle.network,
        spec.gate.timeout_sec,
        Limits::default(),
    )?;
    evidence.gate_stdout = blobs.put(&gate_run.stdout)?;
    evidence.gate_stderr = blobs.put(&gate_run.stderr)?;

    if let Some(reason) = execution_failure(&gate_run, "gate", spec.gate.timeout_sec) {
        return Ok(Outcome::Crash { reason, evidence });
    }
    let gate = if gate_run.exit_code == Some(0) {
        GateResult { status: GateStatus::Pass, failures: Vec::new() }
    } else {
        GateResult {
            status: GateStatus::Fail,
            failures: vec![format!("gate exited with {:?}", gate_run.exit_code)],
        }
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

fn collect(spec: &Spec, work: &Path, blobs: &BlobStore) -> Result<CollectOutcome> {
    let mut evidence = Evidence::default();
    let mut samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut shapes: BTreeMap<String, Metric> = BTreeMap::new();

    for _ in 0..spec.objective.reps {
        let run = oracle::execute_oracle(&spec.oracle, work)?;
        evidence.oracle_stdout.push(blobs.put(&run.stdout)?);
        evidence.oracle_stderr.push(blobs.put(&run.stderr)?);
        evidence.duration_ms += run.duration_ms;

        if let Some(reason) = execution_failure(&run, "oracle", spec.oracle.timeout_sec) {
            return Ok(CollectOutcome::Crash { reason, evidence });
        }
        let result: OracleResult = match serde_json::from_slice(&run.stdout) {
            Ok(result) => result,
            Err(error) => {
                return Ok(CollectOutcome::Invalid {
                    reason: format!("oracle stdout is not a result JSON: {error}"),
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
        }
    }
    metrics.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(CollectOutcome::Done(Collected { metrics, mad, evidence }))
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
                return Err(format!(
                    "metric {} direction does not match the spec",
                    metric.name
                ));
            }
        }
    }
    if previous.is_empty() && !seen.contains_key(&spec.objective.metric) {
        return Err(format!(
            "objective metric {} is missing from the oracle output",
            spec.objective.metric
        ));
    }
    if !previous.is_empty() && seen.len() != previous.len() {
        return Err("metric set changed between repetitions".into());
    }
    Ok(())
}
