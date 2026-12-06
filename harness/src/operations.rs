//! Lab operations: open a generation, measure a baseline, evaluate a candidate, promote a keeper.

use std::path::Path;

use harness_core::event::{
    BaselineMeasured, CandidateMeasured, CandidateProposed, CandidateVerdict, Event, EventBody,
    GenerationClosed, GenerationOpened,
};
use harness_core::hash;
use harness_core::judge::{self, BaselineStats, Judgment};
use harness_core::result::{GateStatus, Metric};
use harness_core::state::{CloseReason, Generation, State, TransformClass, Verdict};
use harness_core::{Error, Result};
use uuid::Uuid;

use crate::git;
use crate::lab::Lab;
use crate::measure::{self, BaselineOutcome, Outcome};
use crate::spec::{Network, Spec};

pub struct Opened {
    pub generation: String,
    pub base: String,
}

/// Clone the subject at the spec's base commit, open a generation, and measure epoch zero.
pub fn init(spec_path: &Path, lab_root: &Path, subject: &Path) -> Result<Opened> {
    let (spec, spec_hash) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    if lab.events().exists() {
        return Err(Error::State(format!(
            "lab already initialized: {}",
            lab.events().display()
        )));
    }
    verify_commit(subject, &spec.generation.base_commit)?;
    std::fs::create_dir_all(lab.root())?;
    std::fs::copy(spec_path, lab.spec())?;
    git::clone_at(subject, &lab.work(), &spec.generation.base_commit)?;

    let mut state = State::default();
    let generation = format!("gen-{}", Uuid::new_v4().simple());
    lab.append(
        &mut state,
        Event::with_generation(
            Some(generation.clone()),
            EventBody::GenerationOpened(GenerationOpened {
                id: generation.clone(),
                class: spec.generation.class,
                spec_hash,
                oracle_hash: hash::hash_parts(&[(
                    "oracle",
                    &serde_json::to_vec(&spec.oracle)?,
                )]),
                gate_hash: hash::hash_parts(&[("gate", &serde_json::to_vec(&spec.gate)?)]),
                base_commit: spec.generation.base_commit.clone(),
                budget: spec.generation.budget.clone(),
                scope: spec.generation.scope.clone(),
            }),
        )?,
    )?;

    measure_baseline(&spec, &lab, &mut state, 0)?;
    Ok(Opened {
        generation,
        base: spec.generation.base_commit,
    })
}

/// Re-measure the baseline at a new epoch. Old verdicts keep their original epoch.
pub fn baseline(spec_path: &Path, lab_root: &Path) -> Result<u32> {
    let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let epoch = generation
        .baseline_epochs
        .iter()
        .map(|e| e.epoch)
        .max()
        .map_or(0, |e| e + 1);
    measure_baseline(&spec, &lab, &mut state, epoch)?;
    Ok(epoch)
}

fn measure_baseline(spec: &Spec, lab: &Lab, state: &mut State, epoch: u32) -> Result<()> {
    require_clean_work(lab)?;
    let blobs = lab.blobs();
    let outcome = measure::baseline(spec, &lab.work(), &blobs)?;
    match outcome {
        BaselineOutcome::Measured(measured) => {
            let generation = open_generation(state)?.id.clone();
            lab.append(
                state,
                Event::with_generation(
                    Some(generation),
                    EventBody::BaselineMeasured(BaselineMeasured {
                        epoch,
                        reps: spec.objective.reps,
                        metrics: measured.metrics,
                        mad: measured.mad,
                        model_state: spec.model_state(),
                    }),
                )?,
            )?;
            Ok(())
        }
        BaselineOutcome::Crash { reason, .. } => Err(Error::Runner(format!(
            "baseline crashed: {reason}"
        ))),
        BaselineOutcome::Invalid { reason, .. } => Err(Error::Runner(format!(
            "baseline invalid: {reason}"
        ))),
    }
}

pub struct Evaluation {
    pub candidate: String,
    pub verdict: Verdict,
    pub reason: Option<String>,
}

/// Measure the given commit, or the current work HEAD when omitted, and record the verdict.
pub fn evaluate(
    spec_path: &Path,
    lab_root: &Path,
    commit: Option<&str>,
) -> Result<Evaluation> {
    let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let (epoch, baseline) = baseline_stats(&generation, &spec)?;
    if !baseline.is_valid(Judgment {
        reps: spec.objective.reps,
        min_effect: spec.objective.min_effect,
        max_relative_spread: spec.objective.max_relative_spread,
    }) {
        return Err(Error::Runner(
            "oracle is invalid: baseline spread exceeds the limit".into(),
        ));
    }

    require_clean_work(&lab)?;
    if let Some(commit) = commit {
        verify_commit(&lab.work(), commit)?;
        if !git::is_ancestor(&lab.work(), &generation.base_commit, commit)? {
            return Err(Error::Runner(format!(
                "candidate {commit} is not a descendant of base {}",
                generation.base_commit
            )));
        }
        git::run(&lab.work(), &["checkout", "--quiet", "--detach", commit])?;
    }
    let commit = git::head(&lab.work())?;

    let candidate = format!("cand-{}", Uuid::new_v4().simple());
    let parent = state.frontier.clone();
    lab.append(
        &mut state,
        Event::with_generation(
            Some(generation.id.clone()),
            EventBody::CandidateProposed(CandidateProposed {
                id: candidate.clone(),
                commit: commit.clone(),
                parent,
                revises: None,
            }),
        )?,
    )?;

    let outcome = measure::measure(&spec, &lab.work(), &lab.blobs())?;
    let (verdict, reason) = match outcome {
        Outcome::Measured(measured) => {
            let value = objective_value(&measured.result.metrics, &spec.objective.metric)?;
            let verdict = judge::decide(
                baseline,
                value,
                spec.objective.direction,
                &measured.result.gate,
                Judgment {
                    reps: spec.objective.reps,
                    min_effect: spec.objective.min_effect,
                    max_relative_spread: spec.objective.max_relative_spread,
                },
            );
            lab.append(
                &mut state,
                Event::with_generation(
                    Some(generation.id.clone()),
                    EventBody::CandidateMeasured(CandidateMeasured {
                        id: candidate.clone(),
                        metrics: measured.result.metrics.clone(),
                        gate: measured.result.gate.clone(),
                        baseline_epoch: epoch,
                    }),
                )?,
            )?;
            (verdict, None)
        }
        Outcome::Crash { reason, .. } => (Verdict::Crash, Some(reason)),
        Outcome::Invalid { reason, .. } => (Verdict::Invalid, Some(reason)),
    };
    lab.append(
        &mut state,
        Event::with_generation(
            Some(generation.id.clone()),
            EventBody::CandidateVerdict(CandidateVerdict {
                id: candidate.clone(),
                verdict,
            }),
        )?,
    )?;
    Ok(Evaluation {
        candidate,
        verdict,
        reason,
    })
}

/// Promote the current frontier. Tune is automatic; optimize needs an explicit approval.
pub fn promote(
    spec_path: &Path,
    lab_root: &Path,
    subject: &Path,
    approve_optimize: bool,
) -> Result<String> {
    let (spec, _) = Spec::load(spec_path)?;
    if spec.oracle.network == Network::Open {
        return Err(Error::Runner(
            "open generations do not promote; run the oracle offline or enforced (harness-design.md 8.4)".into(),
        ));
    }
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();

    match generation.class {
        TransformClass::Tune => {}
        TransformClass::Optimize if approve_optimize => {}
        TransformClass::Optimize => {
            return Err(Error::Runner(
                "optimize promotion needs human approval".into(),
            ));
        }
        TransformClass::Explore => {
            return Err(Error::Runner("explore candidates are memo-only".into()));
        }
    }

    let frontier = state
        .frontier
        .clone()
        .ok_or_else(|| Error::Runner("there is no kept candidate to promote".into()))?;
    let candidate = state
        .candidates
        .get(&frontier)
        .ok_or_else(|| Error::State(format!("unknown frontier {frontier}")))?
        .clone();
    if candidate.generation != generation.id {
        return Err(Error::State("frontier belongs to another generation".into()));
    }

    if git::head(subject)? != generation.base_commit {
        return Err(Error::Runner(
            "subject advanced since the generation opened; open a new generation".into(),
        ));
    }
    if !git::is_clean(subject)? {
        return Err(Error::Runner("subject has uncommitted changes".into()));
    }

    // Re-measure the whole composition before touching the subject.
    require_clean_work(&lab)?;
    let outcome = measure::measure(&spec, &lab.work(), &lab.blobs())?;
    match outcome {
        Outcome::Measured(measured) => {
            if measured.result.gate.status != GateStatus::Pass {
                return Err(Error::Runner(
                    "promotion gate failed; candidate returned to the lab".into(),
                ));
            }
            let (_, baseline) = baseline_stats(&generation, &spec)?;
            let value = objective_value(&measured.result.metrics, &spec.objective.metric)?;
            let verdict = judge::decide(
                baseline,
                value,
                spec.objective.direction,
                &measured.result.gate,
                Judgment {
                    reps: spec.objective.reps,
                    min_effect: spec.objective.min_effect,
                    max_relative_spread: spec.objective.max_relative_spread,
                },
            );
            if verdict != Verdict::Keep {
                return Err(Error::Runner(
                    "candidate no longer clears the objective; promotion stopped".into(),
                ));
            }
        }
        Outcome::Crash { reason, .. } => {
            return Err(Error::Runner(format!("promotion measurement crashed: {reason}")));
        }
        Outcome::Invalid { reason, .. } => {
            return Err(Error::Runner(format!("promotion measurement invalid: {reason}")));
        }
    }

    git::fetch_from(subject, &lab.work(), &candidate.commit)?;
    git::run(subject, &["merge", "--quiet", "--ff-only", "FETCH_HEAD"])?;
    let promoted = git::head(subject)?;
    lab.append(
        &mut state,
        Event::with_generation(
            Some(generation.id.clone()),
            EventBody::GenerationClosed(GenerationClosed { reason: CloseReason::Promoted }),
        )?,
    )?;
    Ok(promoted)
}

fn baseline_stats(generation: &Generation, spec: &Spec) -> Result<(u32, BaselineStats)> {
    let epoch = generation
        .baseline_epochs
        .iter()
        .max_by_key(|e| e.epoch)
        .ok_or_else(|| Error::Runner("no baseline measurement".into()))?;
    let metric = epoch
        .metrics
        .iter()
        .find(|m| m.name == spec.objective.metric)
        .ok_or_else(|| Error::Runner("baseline lacks the objective metric".into()))?;
    let mad = *epoch
        .mad
        .get(&spec.objective.metric)
        .ok_or_else(|| Error::Runner("baseline lacks the objective MAD".into()))?;
    Ok((
        epoch.epoch,
        BaselineStats { median: metric.value, mad },
    ))
}

fn objective_value(metrics: &[Metric], name: &str) -> Result<f64> {
    metrics
        .iter()
        .find(|m| m.name == name)
        .map(|m| m.value)
        .ok_or_else(|| Error::Runner(format!("objective metric {name} is missing")))
}

fn open_generation(state: &State) -> Result<&Generation> {
    let id = state
        .current_generation
        .as_deref()
        .ok_or_else(|| Error::State("no generation is open".into()))?;
    state
        .generations
        .get(id)
        .ok_or_else(|| Error::State(format!("unknown generation {id}")))
}

fn require_clean_work(lab: &Lab) -> Result<()> {
    if !git::is_clean(&lab.work())? {
        return Err(Error::Runner(
            "work tree has uncommitted changes; commit a candidate first".into(),
        ));
    }
    Ok(())
}

fn verify_commit(repo: &Path, commit: &str) -> Result<()> {
    git::run(repo, &["cat-file", "-e", &format!("{commit}^{{commit}}")])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git;
    use std::fs;

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("harness-ops-{}", Uuid::new_v4()))
    }

    /// Entries exchange results through `LAB_RESULT_FILE` (harness-design.md 8.4), never stdout.
    const ORACLE_CMD: &str = "@echo off\r\ncopy /Y result.json \"%LAB_RESULT_FILE%\" >nul\r\n";
    const GATE_CMD: &str = concat!(
        "@echo off\r\n",
        "if exist broken (\r\n",
        "  echo {\"schemaVersion\":1,\"gate\":{\"status\":\"fail\",\"failures\":[\"broken marker present\"]}} > \"%LAB_RESULT_FILE%\"\r\n",
        "  exit /b 0\r\n",
        ")\r\n",
        "echo {\"schemaVersion\":1,\"gate\":{\"status\":\"pass\",\"failures\":[]}} > \"%LAB_RESULT_FILE%\"\r\n",
        "exit /b 0\r\n"
    );

    fn subject_repo(root: &Path) -> String {
        fs::create_dir_all(root).unwrap();
        git::run(root, &["init", "--quiet"]).unwrap();
        git::run(root, &["config", "user.email", "harness@example.invalid"]).unwrap();
        git::run(root, &["config", "user.name", "harness"]).unwrap();
        fs::write(
            root.join("result.json"),
            r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":100.0,"direction":"lower"}]}"#,
        )
        .unwrap();
        fs::write(root.join("oracle.cmd"), ORACLE_CMD).unwrap();
        fs::write(root.join("gate.cmd"), GATE_CMD).unwrap();
        fs::write(root.join(".gitattributes"), "*.cmd text eol=crlf\n").unwrap();
        git::run(root, &["add", "result.json", "oracle.cmd", "gate.cmd", ".gitattributes"]).unwrap();
        git::run(root, &["commit", "--quiet", "-m", "base"]).unwrap();
        git::head(root).unwrap()
    }

    fn write_spec(path: &Path, base: &str) {
        let spec = serde_json::json!({
            "schemaVersion": 1,
            "generation": {
                "class": "tune",
                "baseCommit": base,
                "budget": {
                    "maxIterations": 10,
                    "maxSeconds": 60,
                    "maxTokens": 1000,
                    "revisionCap": 2
                },
                "scope": { "universe": ["result.json"], "current": ["result.json"] }
            },
            "objective": {
                "metric": "ms",
                "direction": "lower",
                "reps": 5,
                "minEffect": 0.02,
                "maxRelativeSpread": 0.1
            },
            "oracle": {
                "command": ["cmd", "/D", "/Q", "/C", "oracle.cmd"],
                "timeoutSec": 10,
                "network": "offline",
                "modelState": "unloaded"
            },
            "gate": { "command": ["cmd", "/D", "/Q", "/C", "gate.cmd"], "timeoutSec": 10 }
        });
        fs::write(path, serde_json::to_vec_pretty(&spec).unwrap()).unwrap();
    }

    #[test]
    fn init_evaluate_promote_vertical_path() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);

        let opened = init(&spec_path, &lab, &subject).unwrap();
        assert_eq!(opened.base, base);
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!(state.generations[&opened.generation].baseline_epochs.len(), 1);

        // A candidate that halves the metric.
        let work = Lab::new(&lab).work();
        fs::write(
            work.join("result.json"),
            r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":50.0,"direction":"lower"}]}"#,
        )
        .unwrap();
        let candidate = git::commit_all(&work, "halve ms").unwrap().unwrap();

        let evaluation = evaluate(&spec_path, &lab, Some(&candidate)).unwrap();
        assert_eq!(evaluation.verdict, Verdict::Keep);

        let promoted = promote(&spec_path, &lab, &subject, false).unwrap();
        assert_eq!(promoted, candidate);
        assert_eq!(git::head(&subject).unwrap(), candidate);
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());

        fs::remove_dir_all(root).unwrap();
    }

    /// An improved metric with a failing gate is reject(gate): exit 0 plus `gate.status = fail`.
    #[test]
    fn gate_failure_is_reject_gate() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(
            work.join("result.json"),
            r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":50.0,"direction":"lower"}]}"#,
        )
        .unwrap();
        fs::write(work.join("broken"), "").unwrap();
        let candidate = git::commit_all(&work, "halve ms but break the gate").unwrap().unwrap();

        let evaluation = evaluate(&spec_path, &lab, Some(&candidate)).unwrap();
        assert_eq!(evaluation.verdict, Verdict::RejectGate);
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.candidates[&evaluation.candidate].status, Verdict::RejectGate.into());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn open_generation_requires_a_log() {
        let state = State::default();
        assert!(open_generation(&state).is_err());
    }
}
