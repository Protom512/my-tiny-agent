use std::path::{Path, PathBuf};
use std::collections::BTreeMap;
use harness_core::event::{ BaselineMeasured, BudgetSpent, CandidateMeasured, CandidateProposed, CandidateVerdict, Event, EventBody,
    GenerationClosed, GenerationOpened, Interpretation, PromoteBlocked, ProposalRefused, RetroFailed, ReviewNotes, };
use harness_core::blob::BlobStore;
use harness_core::hash;
use harness_core::judge::{self, BaselineStats, Judgment};
use harness_core::result::{Direction, GateStatus, Metric};
use harness_core::state::{ Candidate, CandidateStatus, CloseReason, FailedCheck, Generation, GenerationStatus,
    State, TransformClass, Verdict, };
use harness_core::{Error, Result};
use uuid::Uuid;
use crate::git;
use crate::lab::Lab;
use crate::measure::{self, BaselineMeasurement, BaselineOutcome, Evidence, Outcome};
use crate::rules;
use crate::spec::{Network, ObjectiveSpec, Spec};
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};
use std::cell::RefCell;
thread_local! {
    static NARRATION: RefCell<Vec<String>> = RefCell::new(Vec::new());
}
pub(crate) fn narrate(line: String) { NARRATION.with(|buffer| buffer.borrow_mut().push(line)); }
pub(crate) fn flush_narration() {
    NARRATION.with(|buffer| {
        for line in buffer.borrow().iter() { log::info!("{line}"); }
        buffer.borrow_mut().clear();
    });
}
#[derive(Debug)]
pub struct Opened { pub generation: String,     pub base: String, }
pub fn init(
    spec_path: &Path,
    lab_root: &Path,
    subject: &Path,
    proved: Option<(BaselineMeasurement, u32)>,
) -> Result<Opened> {
    let (spec, spec_hash) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    verify_commit(subject, &spec.generation.base_commit)?;
    std::fs::create_dir_all(lab.root())?;
    let mut state = lab.state()?;
    if let Some(open) = state.current_generation.clone() { return Err(Error::State(format!(
            "generation {open} is still open; promote or close it before opening a new one" ))); }
    std::fs::write(lab.root().join("subject"), subject.display().to_string())?;
    if lab.work().exists() {
        let latest = state .generations .values() .max_by_key(|generation| generation.opened_at.clone())
            .ok_or_else(|| {
                Error::Runner(format!("{} belongs to no generation; remove it first", lab.work().display())) })?;
        archive(&lab, &latest.id)?; }
    if spec_path != lab.spec() { std::fs::copy(spec_path, lab.spec())?; }
    git::clone_at(subject, &lab.work(), &spec.generation.base_commit)?;
    let generation = format!("gen-{}", Uuid::new_v4().simple());
    let mut zero: Option<(BaselineMeasurement, f64, u32)> = None;
    if let Some(target) = spec.objective.target {
        let (measured, reps, spent) = match proved {
            Some((measured, reps)) => (measured, reps, 0.0),
            None => {
                let baseline_at = std::time::Instant::now();
                let measured = match measure::baseline(&spec, &lab.work(), &lab.blobs())? {
                    BaselineOutcome::Measured(measured) => measured,
                    BaselineOutcome::Crash { reason, .. } => {
                        return Err(Error::Runner(format!("baseline crashed: {reason}")));
                    }
                    BaselineOutcome::Invalid { reason, .. } => {
                        return Err(Error::Runner(format!("baseline invalid: {reason}")));
                    }
                };
                (measured, spec.objective.reps, baseline_at.elapsed().as_secs_f64())
            }
        };
        let value = measured
            .metrics
            .iter()
            .find(|metric| metric.name == spec.objective.metric)
            .map(|metric| metric.value);
        if value.is_some_and(|value| rules::reaches(value, target, spec.objective.direction)) {
            std::fs::remove_dir_all(lab.work())?;
            return Err(Error::Runner(format!(
                "baseline {} already meets objective.target {}",
                value.unwrap(),
                target
            )));
        }
        zero = Some((measured, spent, reps));
    }
    lab.append(         &mut state,         Event::with_generation(             Some(generation.clone()),
        EventBody::GenerationOpened(GenerationOpened {
            id: generation.clone(),                 class: spec.generation.class, spec_hash,
            oracle_hash: hash::hash_parts(&[("oracle", &serde_json::to_vec(&spec.oracle)?)]),
            gate_hash: hash::hash_parts(&[("gate", &serde_json::to_vec(&spec.gate)?)]),
            base_commit: spec.generation.base_commit.clone(),
            budget: spec.generation.budget.clone(),                 scope: spec.generation.scope.clone(),
        }),         )?,     )?;
    if let Some((measured, spent, reps)) = zero {
        charge(&lab, &mut state, spent)?;
        lab.append(         &mut state,         Event::with_generation(             Some(generation.clone()),
            EventBody::BaselineMeasured(BaselineMeasured { epoch: 0,                 reps,
                metrics: measured.metrics,                 mad: measured.mad,
                model_state: spec.model_state(),             }),         )?,     )?;
    }
    Ok(Opened { generation, base: spec.generation.base_commit }) }
fn open_next_generation(spec_path: &Path, lab: &Lab, state: &mut State) -> Result<String> {
    let (spec, spec_hash) = Spec::load(spec_path)?;
    let previous = state.generations.values().max_by_key(|generation| generation.opened_at.clone())
        .ok_or_else(|| Error::Runner("there is no generation to succeed".into()))?.clone();
    let frontier = state.frontier.clone()
        .ok_or_else(|| Error::Runner("there is no keep candidate to promote".into()))?;
    let keep = state.candidates.get(&frontier)
        .ok_or_else(|| Error::State(format!("unknown frontier {frontier}")))?.clone();
    if keep.generation != previous.id {
        return Err(Error::State("frontier belongs to another generation".into())); }
    let code = lab.archive(&previous.id).join("code");
    if !code.exists() {
        return Err(Error::Runner(format!("{} holds no code to continue from", code.display()))); }
    if lab.work().exists() {
        return Err(Error::Runner(format!(
            "{} already holds a work tree; remove it first", lab.work().display()))); }
    git::clone_at(&code, &lab.work(), &keep.commit)?;
    let generation = format!("gen-{}", Uuid::new_v4().simple());
    let mut zero: Option<(BaselineMeasurement, f64)> = None;
    if let Some(target) = spec.objective.target {
        let baseline_at = std::time::Instant::now();
        let measured = match measure::baseline(&spec, &lab.work(), &lab.blobs())? {
            BaselineOutcome::Measured(measured) => measured,
            BaselineOutcome::Crash { reason, .. } => {
                return Err(Error::Runner(format!("baseline crashed: {reason}")));
            }
            BaselineOutcome::Invalid { reason, .. } => {
                return Err(Error::Runner(format!("baseline invalid: {reason}")));
            }
        };
        let value = measured
            .metrics
            .iter()
            .find(|metric| metric.name == spec.objective.metric)
            .map(|metric| metric.value);
        if value.is_some_and(|value| rules::reaches(value, target, spec.objective.direction)) {
            std::fs::remove_dir_all(lab.work())?;
            return Err(Error::Runner(format!(
                "baseline {} already meets objective.target {}",
                value.unwrap(),
                target
            )));
        }
        zero = Some((measured, baseline_at.elapsed().as_secs_f64()));
    }
    lab.append(         state,         Event::with_generation(             Some(generation.clone()),
        EventBody::GenerationOpened(GenerationOpened {
            id: generation.clone(),                 class: spec.generation.class, spec_hash,
            oracle_hash: hash::hash_parts(&[("oracle", &serde_json::to_vec(&spec.oracle)?)]),
            gate_hash: hash::hash_parts(&[("gate", &serde_json::to_vec(&spec.gate)?)]),
            base_commit: keep.commit.clone(),
            budget: spec.generation.budget.clone(),                 scope: spec.generation.scope.clone(),
        }),         )?,     )?;
    if let Some((measured, spent)) = zero {
        charge(lab, state, spent)?;
        lab.append(         state,         Event::with_generation(             Some(generation.clone()),
            EventBody::BaselineMeasured(BaselineMeasured { epoch: 0,                 reps: spec.objective.reps,
                metrics: measured.metrics,                 mad: measured.mad,
                model_state: spec.model_state(),             }),         )?,     )?;
    }
    narrate(format!("generation {} opened from the keep {}", generation, keep.id));
    Ok(generation) }
pub fn baseline(spec_path: &Path, lab_root: &Path) -> Result<u32> { let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let epoch = generation.baseline_epochs.iter().map(|e| e.epoch).max().map_or(0, |e| e + 1);
    measure_baseline(&spec, &lab, &mut state, epoch)?;
    close_when_budget_spent(spec_path, lab_root)?;
    Ok(epoch) }
fn frontier_deviates(state: &State, metrics: &[Metric]) -> bool {
    let Some(frontier) = state.frontier.as_deref().and_then(|id| state.candidates.get(id)) else { return false };
    metrics.iter().any(|metric| {
        let Some(reference) = frontier.metrics.iter().find(|base| base.name == metric.name) else { return false };
        if reference.value <= 0.0 { return false; }
        match metric.direction {
            Direction::Lower => metric.value > reference.value * 2.0,
            Direction::Higher => metric.value < reference.value / 2.0,
        }
    })
}
fn measure_baseline(spec: &Spec, lab: &Lab, state: &mut State, epoch: u32) -> Result<()> { require_clean_work(lab)?;
    let blobs = lab.blobs();
    let started = std::time::Instant::now();
    let mut outcome = measure::baseline(spec, &lab.work(), &blobs)?;
    if let BaselineOutcome::Measured(measured) = &outcome {
        if frontier_deviates(state, &measured.metrics) {
            narrate(format!("baseline epoch {epoch} deviates from the frontier; re-measuring once"));
            if let BaselineOutcome::Measured(again) = measure::baseline(spec, &lab.work(), &blobs)? {
                outcome = BaselineOutcome::Measured(again); } } }
    charge(lab, state, started.elapsed().as_secs_f64())?;
    match outcome { BaselineOutcome::Measured(measured) => { let generation = open_generation(state)?.id.clone();
            lab.append(                 state,                 Event::with_generation(
                    Some(generation),                     EventBody::BaselineMeasured(BaselineMeasured {
                        epoch,                         reps: spec.objective.reps,
                        metrics: measured.metrics,                         mad: measured.mad,
                        model_state: spec.model_state(),                     }),                 )?, )?;
            Ok(()) }
        BaselineOutcome::Crash { reason, .. } => Err(Error::Runner(format!("baseline crashed: {reason}"))),
        BaselineOutcome::Invalid { reason, .. } => Err(Error::Runner(format!("baseline invalid: {reason}"))), } }
fn charge(lab: &Lab, state: &mut State, seconds: f64) -> Result<()> {
    let Some(generation) = state.current_generation.clone() else { return Ok(()); };
    lab.append(state, Event::with_generation(Some(generation), EventBody::BudgetSpent(BudgetSpent { seconds }))?) }
fn parse_failed_checks(blobs: &BlobStore, evidence: &Evidence) -> Vec<FailedCheck> {
    let stdout = evidence.oracle_stdout.first()
        .and_then(|digest| blobs.get(digest).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let mut checks: BTreeMap<String, String> = BTreeMap::new();
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix("FAIL ") else { continue };
        if let Some((name, reason)) = rest.split_once(' ') {
            checks.entry(name.to_string()).or_insert_with(|| reason.to_string()); } }
    checks.into_iter().map(|(name, reason)| FailedCheck { name, reason }).collect() }
#[derive(Debug)]
pub struct Evaluation { pub candidate: String,     pub verdict: Verdict,     pub reason: Option<String>,
    pub closed: Option<CloseReason>, }
pub fn evaluate(spec_path: &Path, lab_root: &Path, commit: Option<&str>) -> Result<Evaluation> {
    let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let link = Link { parent: state.frontier.clone(), revises: None, base: generation.base_commit.clone() };
    run_candidate(&spec, &lab, &mut state, commit, link, None, true, true, None, None) }
pub fn revise(     spec_path: &Path,     lab_root: &Path,     commit: Option<&str>,     revises: Option<&str>,
) -> Result<Evaluation> { let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let target = match revises {
        Some(id) => id.to_string(),         None => only_pending(&awaiting_revision(&state, &generation.id))?
            .ok_or_else(|| Error::Runner("no candidate awaits a revision".into()))? .id .clone(),     };
    let target = state.candidates.get(&target).ok_or_else(|| Error::State(format!("unknown candidate {target}")))?;
    if target.generation != generation.id {
        return Err(Error::State(format!("candidate {} belongs to another generation", target.id))); }
    if target.status != CandidateStatus::Revise { return Err(Error::Runner(format!(
            "candidate {} is not awaiting a revision (status {:?})", target.id, target.status ))); }
    let link = Link { parent: Some(target.id.clone()),         revises: Some(target.id.clone()),
        base: target.commit.clone(),     };
    run_candidate(&spec, &lab, &mut state, commit, link, None, true, true, None, None) }
#[derive(Debug)]
pub struct Proposal {
    pub candidate: String,     pub commit: String,     pub verdict: Verdict,     pub reason: Option<String>,
    pub closed: Option<CloseReason>,     pub prompt: PathBuf, }
#[derive(Debug, thiserror::Error)]
pub enum ProposeError {    #[error("{0}")]
    Refused(String),
    #[error("the generation was closed ({0:?})")]
    Closed(CloseReason),    #[error(transparent)]
    Other(#[from] Error), }
impl From<std::io::Error> for ProposeError { fn from(error: std::io::Error) -> Self { Self::Other(error.into()) } }
pub fn propose(spec_path: &Path, lab_root: &Path, task: Option<&Path>) -> std::result::Result<Proposal, ProposeError> {
    let outcome = propose_once(spec_path, lab_root, task);
    if let Err(ProposeError::Refused(reason)) = &outcome { record_refusal(lab_root, reason); }
    if crate::interrupt::closed() {
        return match outcome { Err(_) => Err(ProposeError::Closed(CloseReason::Human)), ok => ok }; }
    outcome }
fn record_refusal(lab_root: &Path, reason: &str) { let lab = Lab::new(lab_root);
    let Ok(mut state) = lab.state() else { return };
    let Some(generation) = state.current_generation.clone() else { return };
    let body = EventBody::ProposalRefused(ProposalRefused { reason: reason.to_string() });
    let Ok(event) = Event::with_generation(Some(generation), body) else { return };
    let _ = lab.append(&mut state, event); }
fn remove_interpretation(path: &Path) {
    if path.is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}
fn inspect_interpretation(work: &Path) -> Interpretation {
    let path = work.join("interpretation.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Interpretation { status: "missing".into(), notes: Vec::new(), disclosure: None };
        }
        Err(error) => {
            remove_interpretation(&path);
            return Interpretation {
                status: "invalid-schema".into(),
                notes: vec![format!("interpretation.json could not be read: {error}")],
                disclosure: None,
            };
        }
    };
    let parsed = serde_json::from_str::<serde_json::Value>(&text);
    remove_interpretation(&path);
    let value = match parsed {
        Ok(value) => value,
        Err(error) => {
            return Interpretation {
                status: "invalid-schema".into(),
                notes: vec![format!("interpretation.json is not valid JSON: {error}")],
                disclosure: None,
            };
        }
    };
    let (violations, notes) = validate_interpretation(&value);
    let status = if violations.is_empty() { "present" } else { "invalid-schema" };
    let mut all_notes = violations;
    all_notes.extend(notes);
    Interpretation { status: status.into(), notes: all_notes, disclosure: Some(value) }
}
fn line_count(text: &str) -> usize {
    text.split('\n').count()
}
fn item_text<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
    label: &str,
    violations: &mut Vec<String>,
) -> Option<&'a str> {
    match object.get(field) {
        Some(serde_json::Value::String(text)) => Some(text.as_str()),
        Some(_) => {
            violations.push(format!("{label}.{field} must be a string"));
            None
        }
        None => {
            violations.push(format!("{label}.{field} is required"));
            None
        }
    }
}
fn alternatives_lines(
    object: &serde_json::Map<String, serde_json::Value>,
    label: &str,
    violations: &mut Vec<String>,
) -> usize {
    match object.get("alternatives") {
        Some(serde_json::Value::String(text)) => line_count(text),
        Some(serde_json::Value::Array(items)) => {
            let mut lines = 0;
            for (index, item) in items.iter().enumerate() {
                match item {
                    serde_json::Value::String(text) => lines += line_count(text),
                    _ => violations.push(format!("{label}.alternatives[{index}] must be a string")),
                }
            }
            lines
        }
        Some(_) => {
            violations.push(format!("{label}.alternatives must be a string or an array of strings"));
            0
        }
        None => {
            violations.push(format!("{label}.alternatives is required"));
            0
        }
    }
}
fn validate_item(
    kind: &str,
    position: usize,
    item: &serde_json::Value,
    violations: &mut Vec<String>,
    notes: &mut Vec<String>,
) {
    let label = format!("{kind}[{position}]");
    let Some(object) = item.as_object() else {
        violations.push(format!("{label} must be an object"));
        return;
    };
    let mut lines = 0;
    match kind {
        "assumptions" => {
            if let Some(claim) = item_text(object, "claim", &label, violations) {
                lines += line_count(claim);
            }
            match object.get("blast") {
                Some(serde_json::Value::Array(paths)) => {
                    for (index, path) in paths.iter().enumerate() {
                        if !path.is_string() {
                            violations.push(format!("{label}.blast[{index}] must be a string"));
                        }
                    }
                }
                Some(_) => violations.push(format!("{label}.blast must be an array")),
                None => violations.push(format!("{label}.blast is required")),
            }
        }
        "decisions" => {
            if let Some(decision) = item_text(object, "decision", &label, violations) {
                lines += line_count(decision);
            }
            lines += alternatives_lines(object, &label, violations);
            if let Some(why_not) = item_text(object, "whyNot", &label, violations) {
                lines += line_count(why_not);
            }
            let provenance = match object.get("provenance") {
                Some(serde_json::Value::String(value)) => Some(value.as_str()),
                Some(_) => {
                    violations.push(format!("{label}.provenance must be a string"));
                    None
                }
                None => {
                    violations.push(format!("{label}.provenance is required"));
                    None
                }
            };
            if let Some(provenance) = provenance {
                if !matches!(provenance, "human-confirmed" | "ai-inferred" | "borrowed-convention") {
                    violations.push(format!("{label}.provenance has an invalid value: {provenance}"));
                }
            }
            let reference = match object.get("ref") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(text)) => Some(text.as_str()),
                Some(_) => {
                    violations.push(format!("{label}.ref must be a string or null"));
                    None
                }
            };
            if provenance == Some("human-confirmed")
                && reference.is_none_or(|text| text.trim().is_empty())
            {
                notes.push(format!("{label}: human-confirmed に ref が無いため ai-inferred へ格下げ"));
            }
        }
        "unresolved" => {
            if let Some(text) = item_text(object, "item", &label, violations) {
                lines += line_count(text);
            }
        }
        "objections" => {
            if let Some(claim) = item_text(object, "claim", &label, violations) {
                lines += line_count(claim);
            }
            if let Some(counterexample) = item_text(object, "counterexample", &label, violations) {
                lines += line_count(counterexample);
            }
        }
        _ => {}
    }
    if lines > 3 {
        violations.push(format!("{label} must be 1 to 3 lines, got {lines}"));
    }
}
fn validate_interpretation(value: &serde_json::Value) -> (Vec<String>, Vec<String>) {
    let mut violations = Vec::new();
    let mut notes = Vec::new();
    let Some(object) = value.as_object() else {
        violations.push("interpretation.json must be a JSON object".into());
        return (violations, notes);
    };
    match object.get("schemaVersion") {
        Some(serde_json::Value::Number(number)) if number.as_i64() == Some(1) => {}
        Some(other) => violations.push(format!("schemaVersion must be 1, got {other}")),
        None => violations.push("schemaVersion is required".into()),
    }
    let names = ["assumptions", "decisions", "unresolved", "objections"];
    let mut counts = [0usize; 4];
    for (index, name) in names.iter().enumerate() {
        let Some(entry) = object.get(*name) else { continue };
        let Some(items) = entry.as_array() else {
            violations.push(format!("{name} must be an array"));
            continue;
        };
        counts[index] = items.len();
        for (position, item) in items.iter().enumerate() {
            validate_item(name, position, item, &mut violations, &mut notes);
        }
    }
    let total = counts[0] + counts[1] + counts[2];
    if total > 20 {
        violations.push(format!("assumptions + decisions + unresolved must total at most 20 items, got {total}"));
    }
    (violations, notes)
}
fn propose_once(spec_path: &Path, lab_root: &Path, task: Option<&Path>) -> std::result::Result<Proposal, ProposeError> {
    let (spec, _) = Spec::load(spec_path)?;
    let proposer = spec.proposer().map_err(|error| match error {
        Error::Schema(message) => ProposeError::Refused(message),         other => ProposeError::Other(other), })?;
    let task = match task { Some(path) => Some(std::fs::read(path).map_err(|error| {
                Error::Runner(format!("cannot read task file {}: {error}", path.display()))
            })?),             None => None,         };
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let (generation, _epoch, baseline) = prelude(&lab, &mut state, &generation, &spec, true)?;
    if rules::stop_reason(&state, &generation.id, OffsetDateTime::now_utc(), Some(&spec.objective))
        == Some(CloseReason::Budget)
    {
        close(&lab, &mut state, &generation.id, CloseReason::Budget)?;
        return Err(ProposeError::Closed(CloseReason::Budget)); }
    require_clean_work(&lab)?;
    let link = proposal_link(&state, &generation)?;
    let work = lab.work();
    git::run(&work, &["checkout", "--quiet", "--detach", &link.base])?;
    let snapshot = git::snapshot_repo(&work)?;
    let candidate = format!("cand-{}", Uuid::new_v4().simple());
    let worker = lab.worker(&candidate);
    std::fs::create_dir_all(&worker)?;
    let subject_file = worker.join("subject.txt");
    let earlier = state.candidates_of(&generation.id);
    let revises = link.revises.as_deref().and_then(|id| earlier.iter().copied().find(|other| other.id == id));
    let failed = earlier.iter().rev().find(|candidate| candidate.gate.is_some())
        .map(|candidate| candidate.failed_checks.as_slice()).unwrap_or(&[]);
    let worker_started = OffsetDateTime::now_utc();
    let worker_limit = worker_started + time::Duration::seconds(proposer.timeout_sec as i64);
    let rfc3339 = |at: OffsetDateTime| {
        at.format(&time::format_description::well_known::Rfc3339).unwrap_or_default() };
    let prompt = crate::worker::prompt(&crate::worker::Projection {
        candidate: &candidate,         work: &work,         metric: &spec.objective.metric,
        direction: spec.objective.direction,         baseline: baseline.median,
        scope: &generation.scope.current,         task: task.as_deref(),         earlier: &earlier, revises,
        failed_checks: failed,         started: &rfc3339(worker_started),         limit: &rfc3339(worker_limit),
        subject_file: &subject_file,     });
    let prompt_path = worker.join("prompt.md");
    std::fs::write(&prompt_path, &prompt)?;
    let worker_at = std::time::Instant::now();
    let worker_wall = std::time::SystemTime::now();
    let run = crate::worker::run(proposer, &work, &prompt)?;
    charge(&lab, &mut state, worker_at.elapsed().as_secs_f64())?;
    if let Some(usage) = crate::worker::session_usage(&lab.root().join("sessions"), worker_wall) {
        lab.append(&mut state, Event::with_generation(Some(generation.id.clone()),
            EventBody::WorkerUsage(harness_core::event::WorkerUsage {
                tokens_in: usage.tokens_in, tokens_out: usage.tokens_out, context: usage.context }))?)?; }
    let parent = link.base.clone();
    let reviewer = crate::review::config(lab_root)?;
    let proposed = (|| -> std::result::Result<Proposal, ProposeError> {
        std::fs::write(worker.join("stdout.txt"), &run.stdout)?;
        std::fs::write(worker.join("stderr.txt"), &run.stderr)?;
        let interpretation = inspect_interpretation(&work);
        if let Some(message) =
            refusal(&run, proposer.timeout_sec, &work, &parent, &snapshot, &generation.scope.universe)?
        { return Err(ProposeError::Refused(message)); }
        let mut subject = crate::worker::subject_from_file(&subject_file)
            .unwrap_or_else(|| crate::worker::commit_subject(&run.stdout, &candidate));
        if let Err(error) = crate::rules::check_subject(&subject) {
            narrate(format!("subject {subject:?} rejected ({error}); repairing from stdout or diff"));
            subject = crate::worker::diff_subject(&work, &parent, &run.stdout, &candidate);
            crate::rules::check_subject(&subject).map_err(|error| ProposeError::Refused(error.to_string()))?; }
        let commit = git::commit_all_as(&work, &subject)?
            .ok_or_else(|| ProposeError::Refused("worker left no changes".into()))?;
        let evaluation = run_candidate(&spec, &lab, &mut state, Some(&commit), link, Some(candidate.clone()), false, true,
            reviewer.as_ref(), Some(interpretation))?;
        if evaluation.verdict == Verdict::RejectReview {
            return Err(ProposeError::Refused(evaluation.reason.clone()
                .unwrap_or_else(|| crate::review::REVIEW_REFUSED_PREFIX.into()))); }
        Ok(Proposal { candidate: evaluation.candidate,             commit,             verdict: evaluation.verdict,
            reason: evaluation.reason,             closed: evaluation.closed,             prompt: prompt_path, }) })();
    match proposed { Ok(proposal) => Ok(proposal),         Err(error) => {
            let recorded = lab.state().is_ok_and(|state| state.candidates.contains_key(&candidate));
            if !recorded { clean_up_after_worker(&work, &parent, &snapshot); }
            Err(error) } } }
pub fn proposal_json(proposal: &Proposal) -> serde_json::Value { serde_json::json!({ "candidate": proposal.candidate,
        "commit": proposal.commit, "verdict": proposal.verdict, "reason": proposal.reason, "closed": proposal.closed,
        "prompt": proposal.prompt, }) }
pub struct RunGuard { alive: PathBuf }
impl Drop for RunGuard { fn drop(&mut self) { let _ = std::fs::remove_file(&self.alive); } }
pub fn run_guard(lab_root: &Path) -> Result<RunGuard> {
    let lab = Lab::new(lab_root);
    let alive = lab.root().join("run.alive");
    if alive.exists() {
        let work = lab.work();
        if work.exists() && !git::is_clean(&work)? {
            let head = git::head(&work)?;
            git::discard_changes(&work, &head)?; } }
    std::fs::write(&alive, &[])?;
    Ok(RunGuard { alive }) }
#[derive(Debug)]
pub struct LoopRun {    pub generation: Option<String>,     pub stopped: rules::LoopStop,     pub runs: usize,
    pub results: Vec<serde_json::Value>,    pub closed: Option<CloseReason>, }
pub fn loop_propose(spec_path: &Path, lab_root: &Path, task: &Path, run_limit: Option<usize>, wait_sec: u64,
    auto_promote: Option<&Path>) -> Result<LoopRun> {
    if !task.exists() { return Err(Error::Runner(format!("task file {} does not exist", task.display()))); }
    let lab = Lab::new(lab_root);
    let mut watch = lab.state().ok().and_then(|state| state.current_generation.clone())
        .map(|generation| crate::interrupt::Watch::spawn(lab.events(), generation));
    let mut runs = 0;
    let mut results = Vec::new();
    let mut stopped = None;
    let mut closed = None;
    let mut generation_id = None;
    let mut refusal_cause = None;
    let mut refusal_count = 0;
    while stopped.is_none() { let mut state = lab.state()?;
        let watched = loop_generation(&state).map(|generation| (generation.id.clone(), generation.close_reason));
        generation_id = watched.as_ref().map(|(id, _)| id.clone());
        if state.current_generation.is_none() {
            if succeeds_from_keep(&state) {
                let next = open_next_generation(spec_path, &lab, &mut state)?;
                generation_id = Some(next.clone());
                watch = Some(crate::interrupt::Watch::spawn(lab.events(), next));
                continue; }
            closed = watched.as_ref().and_then(|(_, reason)| *reason);
            stopped = Some(rules::LoopStop::Closed);
            break; }
        match resume(spec_path, lab_root) { Ok(Some(proposal)) => { results.push(proposal_json(&proposal));
                runs += 1;
                refusal_count = 0;
                if proposal.verdict == Verdict::Keep { if let Some(subject) = auto_promote {
                    attempt_auto_promote(spec_path, lab_root, subject, &proposal.candidate); } }
                continue; }
            Ok(None) => {}
            Err(_) if crate::interrupt::closed() => { closed = Some(CloseReason::Human);
                stopped = Some(rules::LoopStop::Closed);
                break; }
            Err(error) => return Err(error), }
        if let Some(reason) = rules::loop_stop(&state, runs, run_limit) {
            if reason == rules::LoopStop::Budget {
                watch = None;
                let generation = state.current_generation.clone().expect("the generation is open");
                close(&lab, &mut state, &generation, CloseReason::Budget)?;
                let mut state = lab.state()?;
                if succeeds_from_keep(&state) {
                    let next = open_next_generation(spec_path, &lab, &mut state)?;
                    generation_id = Some(next.clone());
                    watch = Some(crate::interrupt::Watch::spawn(lab.events(), next));
                    continue; }
                closed = Some(CloseReason::Budget);
                stopped = Some(reason);
                break; }
            closed = watched.as_ref().and_then(|(_, reason)| *reason);
            stopped = Some(reason);
            break; }
        narrate(format!("run {}: proposing a candidate", runs + 1));
        match propose(spec_path, lab_root, Some(task)) { Ok(proposal) => { results.push(proposal_json(&proposal));
                runs += 1;
                refusal_count = 0;
                if proposal.verdict == Verdict::Keep { if let Some(subject) = auto_promote {
                    attempt_auto_promote(spec_path, lab_root, subject, &proposal.candidate); } } }
            Err(ProposeError::Refused(message)) => { results.push(serde_json::json!({ "refusal": message }));
                runs += 1;
                note_refusal(lab_root, &message, &mut refusal_cause, &mut refusal_count);
                watch = None;
                close_when_budget_spent(spec_path, lab_root)?;
                let mut state = lab.state()?;
                if state.current_generation.is_none() {
                    if succeeds_from_keep(&state) {
                        let next = open_next_generation(spec_path, &lab, &mut state)?;
                        generation_id = Some(next.clone());
                        watch = Some(crate::interrupt::Watch::spawn(lab.events(), next));
                        continue; }
                    closed = loop_generation(&state).and_then(|generation| generation.close_reason);
                    stopped = Some(rules::LoopStop::Budget);
                    break; }
                let refusals = loop_generation(&state).map(|generation| refusal_streak(&lab, &generation.id)).unwrap_or(0);
                let wait = wait_after_refusal(refusals, wait_sec);
                if wait > 0 && rules::loop_stop(&state, runs, run_limit).is_none() {
                    std::thread::sleep(std::time::Duration::from_secs(wait)); } }
            Err(ProposeError::Closed(reason)) => { closed = Some(reason);
                stopped = Some(match reason { CloseReason::Budget => rules::LoopStop::Budget, _ => rules::LoopStop::Closed });
                break; }
            Err(ProposeError::Other(error)) => { if crate::interrupt::closed() { closed = Some(CloseReason::Human);
                    stopped = Some(rules::LoopStop::Closed);
                    break; }
                return Err(error); } } }
    drop(watch);
    Ok(LoopRun { generation: generation_id, stopped: stopped.expect("the loop always records a stop"),
        runs,         results,         closed,     }) }
fn attempt_auto_promote(spec_path: &Path, lab_root: &Path, subject: &Path, candidate: &str) {
    let lab = Lab::new(lab_root);
    if let Ok(state) = lab.state() {
        if let Some(notes) = state.candidates.get(candidate).and_then(|record| record.review_notes.as_deref()) {
            record_promote_blocked(&lab, candidate, &format!("review notes require a manual promote: {notes}"));
            return; } }
    match try_promote(spec_path, lab_root, subject, true) {
        Ok(PromoteOutcome::Promoted(commit)) => {
            log::info!("auto-promote: the keep {candidate} landed on the subject at {commit}"); }
        Ok(PromoteOutcome::Blocked(reason)) => record_promote_blocked(&lab, candidate, &reason),
        Err(error) => record_promote_blocked(&lab, candidate, &error.to_string()), } }
fn record_promote_blocked(lab: &Lab, candidate: &str, reason: &str) {
    log::warn!("auto-promote blocked for {candidate}: {reason}");
    let Ok(mut state) = lab.state() else { return };
    if let Ok(event) = Event::with_generation(state.current_generation.clone(),
        EventBody::PromoteBlocked(PromoteBlocked { id: candidate.to_string(), reason: reason.to_string() })) {
        let _ = lab.append(&mut state, event); } }
fn succeeds_from_keep(state: &State) -> bool {
    state.current_generation.is_none() && loop_generation(state).is_some_and(|generation| {
        generation.close_reason == Some(CloseReason::Budget)
            && rules::keep_awaits_promotion(state, &generation.id) }) }
fn wait_after_refusal(streak: usize, wait_sec: u64) -> u64 {
    if streak < 5 { return wait_sec; }
    let exponent = (streak - 5).min(30) as u32;
    8u64.saturating_mul(1u64 << exponent).min(900) }
fn refusal_streak(lab: &Lab, generation: &str) -> usize { let mut streak = 0;
    let record = harness_core::log::load(&lab.events()).unwrap_or_default();
    for event in record.into_iter().rev() {
        if event.generation.as_deref() != Some(generation) { break; }
        match event.body { EventBody::CandidateProposed(_) => break,
            EventBody::ProposalRefused(_) => streak += 1,
            _ => {} } }
    streak }
fn refusal_cause_key(reason: &str) -> &str {
    match reason.find(" (") { Some(at) => &reason[..at], None => reason } }
fn note_refusal(lab_root: &Path, reason: &str, cause: &mut Option<String>, count: &mut usize) {
    let key = refusal_cause_key(reason);
    *count = if cause.as_deref() == Some(key) { *count + 1 } else { 1 };
    *cause = Some(key.to_string());
    if *count == 3 { append_refusal_feedback(lab_root, reason); } }
fn append_refusal_feedback(lab_root: &Path, reason: &str) {
    use std::io::Write;
    let path = Lab::new(lab_root).root().join("task.md");
    let written = std::fs::OpenOptions::new().create(true).append(true).open(&path)
        .and_then(|mut file| writeln!(file, "\n## 拒否フィードバック(自動)\nこの理由で3回拒否された: 「{reason}」\n以降の提案はこの指摘に必ず従うこと。"));
    if let Err(error) = written { log::warn!("task.md refusal feedback append failed: {error}"); } }
const REVIEW_ESCALATION_LIMIT: usize = 3;
fn review_refusal_streak(lab: &Lab, generation: &str, cause: &str) -> usize { let mut streak = 0;
    let record = harness_core::log::load(&lab.events()).unwrap_or_default();
    for event in record.into_iter().rev() {
        if event.generation.as_deref() != Some(generation) { break; }
        match event.body { EventBody::ProposalRefused(refused) => {
                if refusal_cause_key(&refused.reason) == cause { streak += 1; } else { break; } }
            EventBody::CandidateVerdict(CandidateVerdict { verdict, .. }) if verdict != Verdict::RejectReview => break,
            _ => {} } }
    streak }
fn append_review_feedback(lab_root: &Path, reason: &str) {
    use std::io::Write;
    let path = Lab::new(lab_root).root().join("task.md");
    let written = std::fs::OpenOptions::new().create(true).append(true).open(&path)
        .and_then(|mut file| writeln!(file, "\n## レビューフィードバック(自動)\nレビュアーがこの指摘で候補を拒否した: 「{reason}」\n以降の提案はこの指摘に必ず従うこと。"));
    if let Err(error) = written { log::warn!("task.md review feedback append failed: {error}"); } }
fn gate_verdict(spec: &Spec, lab: &Lab, state: &mut State, generation: &Generation, candidate: &str,
    base: &str, commit: &str, value: f64, baseline: f64, reviewer: &crate::spec::ProposerSpec,
) -> Result<(Verdict, Option<String>)> {
    let Some(message) = crate::review::run(spec, lab, candidate, base, commit, value, baseline, reviewer)? else {
        return Ok((Verdict::Keep, None)); };
    let cause = refusal_cause_key(&message);
    let streak = review_refusal_streak(lab, &generation.id, cause);
    if streak == 0 { append_review_feedback(lab.root(), &message); }
    if streak + 1 >= REVIEW_ESCALATION_LIMIT {
        lab.append(state, Event::with_generation(Some(generation.id.clone()),
            EventBody::ReviewNotes(ReviewNotes { id: candidate.to_string(), reason: message.clone() }))?)?;
        narrate(format!("review {candidate} notes"));
        return Ok((Verdict::Keep, Some(message))); }
    narrate(format!("review {candidate} refuse"));
    Ok((Verdict::RejectReview, Some(message)))
}
fn close_when_budget_spent(spec_path: &Path, lab_root: &Path) -> Result<()> {
    let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let Some(generation) = state.current_generation.clone() else { return Ok(()); };
    let spent = rules::stop_reason(&state, &generation, OffsetDateTime::now_utc(), Some(&spec.objective))
        == Some(CloseReason::Budget);
    if spent {
        close(&lab, &mut state, &generation, CloseReason::Budget)?; }
    Ok(()) }
fn resume(spec_path: &Path, lab_root: &Path) -> Result<Option<Proposal>> {
    let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let reviewer = crate::review::config(lab_root)?;
    let generation = open_generation(&state)?.clone();
    let pending = state .candidates_of(&generation.id) .into_iter()
        .filter(|candidate| matches!(candidate.status, CandidateStatus::Proposed | CandidateStatus::Measured))
        .min_by_key(|candidate| candidate.seq).cloned();
    let Some(target) = pending else { return Ok(None); };
    let commit = target.commit.clone();
    let prompt = lab.worker(&target.id).join("prompt.md");
    if target.status == CandidateStatus::Proposed {
        narrate(format!("run: measuring the unmeasured candidate {}", target.id));
        let link = Link { parent: target.parent.clone(), revises: target.revises.clone(), base: commit.clone() };
        let evaluation = run_candidate(&spec, &lab, &mut state, Some(&commit), link, Some(target.id.clone()), false, false,
            reviewer.as_ref(), None)?;
        return Ok(Some(Proposal { candidate: evaluation.candidate, commit, verdict: evaluation.verdict,
            reason: evaluation.reason, closed: evaluation.closed, prompt })); }
    if target.status == CandidateStatus::Measured {
        narrate(format!("run: judging the unjudged candidate {}", target.id));
        let (_, baseline) = baseline_stats(&generation, &spec)?;
        let value = objective_value(&target.metrics, &spec.objective.metric)?;
        let gate = target.gate.clone().ok_or_else(|| Error::State(format!(
            "candidate {} has no measurement to judge", target.id )))?;
        let verdict = judge::decide(baseline, value, spec.objective.direction, &gate,
            Judgment { reps: spec.objective.reps, min_effect: spec.objective.min_effect,
                max_relative_spread: spec.objective.max_relative_spread, target: spec.objective.target });
        let (verdict, reason) = if verdict == Verdict::Keep {
            let base = target.parent.clone().unwrap_or_else(|| generation.base_commit.clone());
            match reviewer.as_ref() {
                Some(reviewer) => gate_verdict(&spec, &lab, &mut state, &generation, &target.id,
                    &base, &commit, value, baseline.median, reviewer)?,
                None => (verdict, None),         }     } else { (verdict, None) };
        let verdict_at = std::time::Instant::now();
        lab.append(&mut state, Event::with_generation(Some(generation.id.clone()),
            EventBody::CandidateVerdict(CandidateVerdict { id: target.id.clone(), verdict }))?)?;
        narrate(format!("candidate_verdict {} {verdict:?}", target.id));
        charge(&lab, &mut state, verdict_at.elapsed().as_secs_f64())?;
        let closed = close_if_stopped(&lab, &mut state, &spec.objective)?;
        return Ok(Some(Proposal { candidate: target.id.clone(), commit, verdict, reason, closed, prompt })); }
    Ok(None) }
fn loop_generation(state: &State) -> Option<&Generation> {
    state .current_generation .as_ref() .and_then(|id| state.generations.get(id))
        .or_else(|| state.generations.values().max_by_key(|generation| generation.opened_at.clone())) }
fn clean_up_after_worker(work: &Path, parent: &str, snapshot: &git::RepoSnapshot) {
    if let Err(error) = git::restore_repo(work, snapshot) { log::warn!("harness: {error}"); }
    if let Err(error) = git::discard_changes(work, parent) { log::warn!("harness: {error}"); } }
fn refusal(run: &crate::worker::WorkerRun, timeout_sec: u64, work: &Path, base: &str, snapshot: &git::RepoSnapshot, universe: &[String]) -> Result<Option<String>> {
    if run.timed_out {
        let mut reason = format!("worker timed out after {timeout_sec}s");
        if let Some(report) = final_report(work) {
            let spent = capped(&report.spent);
            let unfinished = capped(&report.unfinished);
            let mut parts = Vec::new();
            if !spent.is_empty() { parts.push(format!("spent {spent}")); }
            if !unfinished.is_empty() { parts.push(format!("unfinished {unfinished}")); }
            if !parts.is_empty() { reason.push_str("; final report: ");
                reason.push_str(&parts.join(" / ")); } }
        return Ok(Some(reason)); }
    if let Some(seconds) = run.silent { return Ok(Some(format!("worker was silent for {seconds}s"))); }
    if run.exit_code != Some(0) { let code = run.exit_code.map_or("unknown".to_string(), |code| code.to_string());
        let last_words = String::from_utf8_lossy(&run.stderr)
            .lines().rev().map(str::trim).find(|line| !line.is_empty())
            .map(|line| line.chars().take(200).collect::<String>());
        return Ok(Some(match last_words {
            Some(line) => format!("worker exited with code {code}: {line}"),
            None => format!("worker exited with code {code}"),
        })); }
    if git::head(work)?.as_str() != base { return Ok(Some("worker moved HEAD".into())); }
    if git::snapshot_repo(work)? != *snapshot { return Ok(Some("worker edited the repository's configuration".into()));
    }
    if !run.timed_out && !git::tracked(work)?.iter().any(|path| path == "final-report.json") {
        let _ = std::fs::remove_file(work.join("final-report.json")); }
    let changes = git::changes(work)?;
    if changes.is_empty() { return Ok(Some("worker left no changes".into())); }
    let outside = crate::worker::out_of_scope(&changes, universe);
    Ok((!outside.is_empty()).then(|| format!("worker edited out of scope: {}", outside.join(", ")))) }
#[derive(serde::Deserialize)]
struct FinalReport { #[serde(default)] spent: String,     #[serde(default)] unfinished: String, }
fn capped(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= 200 { trimmed.to_string() }
    else { trimmed.chars().take(200).collect() } }
const FINAL_REPORT_LIMIT: u64 = 64 * 1024;
fn final_report(work: &Path) -> Option<FinalReport> {
    let path = work.join("final-report.json");
    if std::fs::metadata(&path).ok()?.len() > FINAL_REPORT_LIMIT { return None; }
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok() }
struct Link { parent: Option<String>,     revises: Option<String>,     base: String, }
pub(crate) fn awaiting_revision<'a>(state: &'a State, generation: &str) -> Vec<&'a Candidate> {
    state .candidates_of(generation) .into_iter() .filter(|candidate| { candidate.status == CandidateStatus::Revise
                && !state .candidates .values() .any(|other| other.revises.as_deref() == Some(candidate.id.as_str()))
        }) .collect() }
fn only_pending<'a>(pending: &[&'a Candidate]) -> Result<Option<&'a Candidate>> { match pending {
        [only] => Ok(Some(only)),         [] => Ok(None),         many => {
            Err(Error::Runner(format!("{} candidates await a revision; name one with --revises", many.len()))) } } }
fn proposal_link(state: &State, generation: &Generation) -> Result<Link> {
    if let Some(only) = only_pending(&awaiting_revision(state, &generation.id))? { return Ok(Link {
            parent: Some(only.id.clone()),             revises: Some(only.id.clone()),
            base: only.commit.clone(),         }); }
    let frontier = state.frontier.as_deref().and_then(|id| state.candidates.get(id));
    Ok(match frontier { Some(frontier) if frontier.generation == generation.id => {
            Link { parent: Some(frontier.id.clone()), revises: None, base: frontier.commit.clone() } }
        _ => Link { parent: None, revises: None, base: generation.base_commit.clone() },     }) }
fn prelude(     lab: &Lab,     state: &mut State,     generation: &Generation,     spec: &Spec,
    apply_stop_rules: bool, ) -> Result<(Generation, u32, BaselineStats)> {
    if apply_stop_rules && let Some(reason) = close_if_stopped(lab, state, &spec.objective)? {
        return Err(Error::Runner(format!("generation closed ({reason:?}); open a new one"))); }
    if generation.baseline_epochs.is_empty() {
        require_clean_work(lab)?;
        let head = git::head(&lab.work())?;
        if head != spec.generation.base_commit {
            git::run(&lab.work(), &[
                "checkout", "--quiet", "--detach", &spec.generation.base_commit,
            ])?; }
        let measured = measure_baseline(spec, lab, state, 0);
        if head != spec.generation.base_commit {
            git::run(&lab.work(), &["checkout", "--quiet", "--detach", &head])?; }
        measured?; }
    let generation = open_generation(state)?.clone();
    let measured = baseline_stats(&generation, spec)?;
    let (epoch, baseline) = measured;
    if !baseline.is_valid(Judgment { reps: spec.objective.reps,         min_effect: spec.objective.min_effect,
        max_relative_spread: spec.objective.max_relative_spread, target: spec.objective.target,     }) {
        return Err(Error::Runner("oracle is invalid: baseline spread exceeds the limit".into())); }
    Ok((generation, epoch, baseline)) }
fn run_candidate(     spec: &Spec,     lab: &Lab,     state: &mut State,     commit: Option<&str>,
    link: Link,     named: Option<String>,     apply_stop_rules: bool,     records_proposal: bool,
    review: Option<&crate::spec::ProposerSpec>, interpretation: Option<Interpretation>,
) -> Result<Evaluation> {
    let generation = open_generation(state)?.clone();
    let (generation, epoch, baseline) = prelude(lab, state, &generation, spec, apply_stop_rules)?;
    require_clean_work(lab)?;
    if let Some(commit) = commit { verify_commit(&lab.work(), commit)?;
        git::run(&lab.work(), &["checkout", "--quiet", "--detach", commit])?; }
    let commit = git::head(&lab.work())?;
    if !git::is_ancestor(&lab.work(), &link.base, &commit)? {
        return Err(Error::Runner(format!("candidate {commit} is not a descendant of {}", link.base))); }
    let candidate = named.unwrap_or_else(|| format!("cand-{}", Uuid::new_v4().simple()));
    if records_proposal {
        let proposed = CandidateProposed {
            id: candidate.clone(),                 commit: commit.clone(),
            parent: link.parent,                 revises: link.revises,
        }.carry_interpretation(interpretation);
        lab.append(         state,         Event::with_generation(             Some(generation.id.clone()),
            EventBody::CandidateProposed(proposed),         )?, )?;
        narrate(format!("candidate_proposed {candidate}")); }
    let measured_at = std::time::Instant::now();
    let outcome = measure::measure(spec, &lab.work(), &lab.blobs())?;
    let measured_seconds = measured_at.elapsed().as_secs_f64();
    let judgment = Judgment { reps: spec.objective.reps,         min_effect: spec.objective.min_effect,
        max_relative_spread: spec.objective.max_relative_spread, target: spec.objective.target };
    let (verdict, reason, _failed_checks, objective) = match outcome { Outcome::Measured(measured) => {
            let value = objective_value(&measured.result.metrics, &spec.objective.metric)?;
            let verdict = judge::decide(                 baseline,                 value,
                spec.objective.direction,                 &measured.result.gate,                 judgment,             );
            let verdict = match verdict { Verdict::RejectGate
                    if state.revision_depth(&candidate) < generation.budget.revision_cap as usize => { Verdict::Revise }
                other => other,             };
            let verdict = if verdict == Verdict::Keep && !spec.discrimination.is_disabled() {
                let proved_at = std::time::Instant::now();
                let report = crate::discriminate::prove(spec, &lab.work(), &lab.blobs(), &link.base)?;
                charge(lab, state, proved_at.elapsed().as_secs_f64())?;
                narrate(format!("discrimination {candidate} {}", report.summary()));
                if report.undiscriminated() { Verdict::Undiscriminated } else { verdict }
            } else { verdict };
            let failed_checks = parse_failed_checks(&lab.blobs(), &measured.evidence);
            let verdict = if verdict == Verdict::Keep && !failed_checks.is_empty() {
                if state.revision_depth(&candidate) < generation.budget.revision_cap as usize {
                    narrate(format!(
                        "candidate {candidate} keeps a failing check ({}), awaiting a revision",
                        failed_checks.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                    Verdict::Revise
                } else {
                    narrate(format!(
                        "candidate {candidate} keeps a failing check ({}), rejecting",
                        failed_checks.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                    Verdict::RejectMetric
                }
            } else { verdict };
            charge(lab, state, measured_seconds)?;
            lab.append(                 state,                 Event::with_generation(
                    Some(generation.id.clone()), EventBody::CandidateMeasured(CandidateMeasured {
                        id: candidate.clone(), metrics: measured.result.metrics.clone(),
                        gate: measured.result.gate.clone(),                         baseline_epoch: epoch,
                        failed_checks: failed_checks.clone(),                     }),                 )?,             )?;
            narrate(format!("candidate_measured {candidate}"));
            (verdict, None, failed_checks, Some(value)) }
        Outcome::Crash { reason, .. } => { charge(lab, state, measured_seconds)?; (Verdict::Crash, Some(reason), Vec::new(), None) }
        Outcome::Invalid { reason, .. } => { charge(lab, state, measured_seconds)?; (Verdict::Invalid, Some(reason), Vec::new(), None) }     };
    let (verdict, reason) = match (verdict, review, objective) {
        (Verdict::Keep, Some(reviewer), Some(value)) => gate_verdict(spec, lab, state, &generation,
            &candidate, &link.base, &commit, value, baseline.median, reviewer)?,
        (verdict, _, _) => (verdict, reason),     };
    let verdict_at = std::time::Instant::now();
    lab.append(         state,         Event::with_generation(             Some(generation.id.clone()),
            EventBody::CandidateVerdict(CandidateVerdict { id: candidate.clone(), verdict }),         )?, )?;
    narrate(format!("candidate_verdict {candidate} {verdict:?}"));
    charge(lab, state, verdict_at.elapsed().as_secs_f64())?;
    let closed = close_if_stopped(lab, state, &spec.objective)?;
    Ok(Evaluation { candidate, verdict, reason, closed }) }
#[derive(Debug)]
pub enum PromoteOutcome { Promoted(String), Blocked(String) }
pub fn promote(spec_path: &Path, lab_root: &Path, subject: &Path, approve_optimize: bool) -> Result<String> {
    match try_promote(spec_path, lab_root, subject, approve_optimize)? {
        PromoteOutcome::Promoted(commit) => Ok(commit),
        PromoteOutcome::Blocked(reason) => Err(Error::Runner(reason)), } }
pub fn try_promote(spec_path: &Path, lab_root: &Path, subject: &Path, approve_optimize: bool) -> Result<PromoteOutcome> {
    let (spec, _) = Spec::load(spec_path)?;
    if spec.oracle.network == Network::Open { return Ok(PromoteOutcome::Blocked(
            "open generations do not promote; run the oracle offline or enforced (harness-design.md 8.4)"
                .into(),         )); }
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let mut keeps: Vec<(String, u32, String, Option<f64>)> = state.candidates.values()
        .filter(|candidate| candidate.status == CandidateStatus::Keep)
        .filter_map(|candidate| state.generations.get(&candidate.generation)
            .map(|generation| (generation.opened_at.clone(), candidate.seq, candidate.id.clone(),
                candidate.metrics.iter().find(|metric| metric.name == spec.objective.metric).map(|metric| metric.value))))
        .collect();
    if keeps.is_empty() { return Ok(PromoteOutcome::Blocked("there is no keep candidate to promote".into())); }
    keeps.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let newest = keeps.last().cloned().unwrap();
    let id = match spec.objective.direction { harness_core::result::Direction::Lower =>
            keeps.iter().filter(|keep| keep.3.is_some()).min_by(|a, b|
                a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal)),
        harness_core::result::Direction::Higher =>
            keeps.iter().filter(|keep| keep.3.is_some()).max_by(|a, b|
                a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal)), }
        .map(|keep| keep.2.clone()).unwrap_or(newest.2);
    let candidate = state.candidates.get(&id)
        .ok_or_else(|| Error::State(format!("unknown candidate {id}")))?.clone();
    let generation = state.generations.get(&candidate.generation)
        .ok_or_else(|| Error::State(format!("unknown generation {}", candidate.generation)))?.clone();
    let was_open = generation.status == GenerationStatus::Open;
    let code = if was_open { lab.work() } else { lab.archive(&generation.id).join("code") };
    match generation.class { TransformClass::Tune => {}
        TransformClass::Optimize if approve_optimize => {}
        TransformClass::Optimize => { return Ok(PromoteOutcome::Blocked("optimize promotion needs human approval".into())); }
        TransformClass::Explore => { return Ok(PromoteOutcome::Blocked("explore candidates are memo-only".into())); } }
    if !git::modified_tracked(subject)?.is_empty() { return Ok(PromoteOutcome::Blocked(
        "subject has modified tracked files; commit or stash them, the ff-only merge refuses to overwrite them".into(), )); }
    let head = git::head(subject)?;
    let ancestor = git::is_ancestor(&code, &head, &candidate.commit).unwrap_or(false);
    if !ancestor { return Ok(PromoteOutcome::Blocked(format!(
            "subject is at {head}; the keep {} must sit on it or ahead of it", candidate.commit ))); }
    if !code.exists() { return Ok(PromoteOutcome::Blocked(format!(
            "{} holds no code to re-measure; the generation cannot promote", code.display() ))); }
    if was_open { if let Err(error) = require_clean_work(&lab) {
        return Ok(PromoteOutcome::Blocked(error.to_string())); } }
    else if !git::is_clean(&code)? {
        return Ok(PromoteOutcome::Blocked("the archived code has uncommitted changes".into())); }
    let promotion_at = std::time::Instant::now();
    log::info!("promote: measuring the keep {} again", candidate.id);
    let outcome = measure::measure(&spec, &code, &lab.blobs())?;
    if was_open { charge(&lab, &mut state, promotion_at.elapsed().as_secs_f64())?; }
    match outcome { Outcome::Measured(measured) => { if measured.result.gate.status != GateStatus::Pass {
                return Ok(PromoteOutcome::Blocked("promotion gate failed; candidate returned to the lab".into())); }
            let (_, baseline) = baseline_stats(&generation, &spec)?;
            let value = objective_value(&measured.result.metrics, &spec.objective.metric)?;
            let verdict = judge::decide(                 baseline,                 value,
                spec.objective.direction,                 &measured.result.gate,                 Judgment {
                    reps: spec.objective.reps,                     min_effect: spec.objective.min_effect,
                    max_relative_spread: spec.objective.max_relative_spread,
                    target: spec.objective.target,                 },             );
            if verdict != Verdict::Keep { return Ok(PromoteOutcome::Blocked(
                    "candidate no longer clears the objective; promotion stopped".into(), )); } }
        Outcome::Crash { reason, .. } => {
            return Ok(PromoteOutcome::Blocked(format!("promotion measurement crashed: {reason}"))); }
        Outcome::Invalid { reason, .. } => {
            return Ok(PromoteOutcome::Blocked(format!("promotion measurement invalid: {reason}"))); } }
    log::info!("promote: landing the keep {} on the subject", candidate.id);
    git::fetch_from(subject, &code, &candidate.commit)?;
    git::run(subject, &["merge", "--quiet", "--ff-only", "FETCH_HEAD"])?;
    let promoted = git::head(subject)?;
    if was_open && state.frontier.as_deref() == Some(candidate.id.as_str()) {
        close(&lab, &mut state, &generation.id, CloseReason::Promoted)?; }
    Ok(PromoteOutcome::Promoted(promoted)) }
pub fn landed(lab_root: &Path, subject: &Path) -> Result<Option<bool>> {
    let lab = Lab::new(lab_root);
    git::require_repo_root(subject)?;
    let state = lab.state()?;
    let mut keeps: Vec<(String, u32, String)> = state
        .candidates
        .values()
        .filter(|candidate| candidate.status == CandidateStatus::Keep)
        .filter_map(|candidate| {
            state
                .generations
                .get(&candidate.generation)
                .map(|generation| (generation.opened_at.clone(), candidate.seq, candidate.id.clone()))
        })
        .collect();
    keeps.sort();
    let Some((_, _, id)) = keeps.pop() else { return Ok(None) };
    let commit = state.candidates[&id].commit.clone();
    let head = git::head(subject)?;
    Ok(Some(git::is_ancestor(subject, &commit, &head).unwrap_or(false))) }
pub struct Closed { pub generation: String,     pub reason: CloseReason,     pub archive: PathBuf, }
pub fn close_generation(lab_root: &Path) -> Result<Closed> { let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.id.clone();
    let archive = close(&lab, &mut state, &generation, CloseReason::Human)?;
    Ok(Closed { generation, reason: CloseReason::Human, archive }) }
fn close_if_stopped(lab: &Lab, state: &mut State, objective: &ObjectiveSpec) -> Result<Option<CloseReason>> {
    let generation = open_generation(state)?.id.clone();
    match rules::stop_reason(state, &generation, OffsetDateTime::now_utc(), Some(objective)) {
        Some(reason) => {
            close(lab, state, &generation, reason)?;
            Ok(Some(reason)) }
        None => Ok(None),     } }
fn close(lab: &Lab, state: &mut State, generation: &str, reason: CloseReason) -> Result<PathBuf> {
    lab.append(         state,         Event::with_generation(             Some(generation.to_string()),
            EventBody::GenerationClosed(GenerationClosed { reason }),         )?,     )?;
    if let Err(error) = crate::retro::run(lab.root(), Some(generation)) {
        let body = EventBody::RetroFailed(RetroFailed { reason: error.to_string() });
        if let Ok(event) = Event::with_generation(Some(generation.to_string()), body) {
            let _ = lab.append(state, event); } }
    archive(lab, generation) }
fn archive(lab: &Lab, generation: &str) -> Result<PathBuf> { let archive = lab.archive(generation);
    std::fs::create_dir_all(&archive)?;
    if lab.work().exists() { let code = archive.join("code");
        if code.exists() { return Err(Error::Runner(format!(
                "{} already holds the archived code; remove the work tree first", code.display() ))); }
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop { match std::fs::rename(lab.work(), &code) { Ok(()) => break,
                Err(error) if (error.kind() == std::io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(32)) && std::time::Instant::now() < until => {
                    std::thread::sleep(std::time::Duration::from_millis(200)); }
                Err(error) => return Err(error.into()) } }
        strip_build_artifacts(&code)?; }
    if lab.spec().exists() { std::fs::copy(lab.spec(), archive.join("spec.json"))?; }
    Ok(archive) }
const BUILD_ARTIFACT_DIRS: [&str; 2] = ["target", "node_modules"];
fn strip_build_artifacts(code: &Path) -> Result<()> { for name in BUILD_ARTIFACT_DIRS {
        let artifact = code.join(name);
        if artifact.is_dir() { std::fs::remove_dir_all(&artifact)?; } }
    Ok(()) }
pub const PRUNE_DEFAULT_DAYS: u64 = 14;
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneEntry { pub lab: String, pub generation: String, pub archive: PathBuf, pub bytes: u64, }
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport { pub dry_run: bool, pub older_than_days: u64, pub entries: Vec<PruneEntry>, pub bytes: u64, }
pub fn prune_labs(labs_parent: &Path, older_than_days: u64, dry_run: bool) -> Result<PruneReport> {
    let labs = labs_parent.join(".harness").join("labs");
    if !labs.is_dir() { return Err(Error::Runner(format!(
            "{} holds no .harness/labs to prune", labs_parent.display()))); }
    let cutoff = OffsetDateTime::now_utc() - Duration::days(older_than_days.min(10_000) as i64);
    let mut report = PruneReport { dry_run, older_than_days, ..Default::default() };
    for found in std::fs::read_dir(&labs)? { let found = found?; let path = found.path();
        if !path.is_dir() || !path.join("spec.json").is_file() { continue; }
        let lab = Lab::new(&path);
        let state = match lab.state() { Ok(state) => state, Err(_) => continue };
        if state.current_generation.is_some() { continue; }
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        for (id, generation) in &state.generations {
            if generation.status != GenerationStatus::Closed { continue; }
            let Some(closed_at) = generation.closed_at.as_deref() else { continue };
            let Ok(closed) = OffsetDateTime::parse(closed_at, &Rfc3339) else { continue };
            if closed >= cutoff { continue; }
            let archive = lab.archive(id);
            if !archive.is_dir() { continue; }
            let bytes = tree_bytes(&archive)?;
            if !dry_run { std::fs::remove_dir_all(&archive)?; }
            report.entries.push(PruneEntry { lab: name.clone(), generation: id.clone(), archive, bytes }); } }
    report.entries.sort_by(|a, b| (&a.lab, &a.generation).cmp(&(&b.lab, &b.generation)));
    report.bytes = report.entries.iter().map(|entry| entry.bytes).sum();
    Ok(report) }
fn tree_bytes(path: &Path) -> Result<u64> { let mut total = 0;
    for found in std::fs::read_dir(path)? { let found = found?; let child = found.path();
        if found.file_type().map(|kind| kind.is_dir()).unwrap_or(false) { total += tree_bytes(&child)?; }
        else { total += found.metadata()?.len(); } }
    Ok(total) }
fn baseline_stats(generation: &Generation, spec: &Spec) -> Result<(u32, BaselineStats)> {
    let epoch = generation .baseline_epochs .iter() .max_by_key(|e| e.epoch)
        .ok_or_else(|| Error::Runner("no baseline measurement".into()))?;
    let metric = epoch .metrics .iter() .find(|m| m.name == spec.objective.metric)
        .ok_or_else(|| Error::Runner("baseline lacks the objective metric".into()))?;
    let mad = *epoch .mad .get(&spec.objective.metric)
        .ok_or_else(|| Error::Runner("baseline lacks the objective MAD".into()))?;
    Ok((epoch.epoch, BaselineStats { median: metric.value, mad })) }
fn objective_value(metrics: &[Metric], name: &str) -> Result<f64> {
    metrics .iter() .find(|m| m.name == name) .map(|m| m.value)
        .ok_or_else(|| Error::Runner(format!("objective metric {name} is missing"))) }
fn open_generation(state: &State) -> Result<&Generation> { let id =
        state.current_generation.as_deref().ok_or_else(|| Error::State("no generation is open".into()))?;
    state.generations.get(id).ok_or_else(|| Error::State(format!("unknown generation {id}"))) }
fn require_clean_work(lab: &Lab) -> Result<()> { if !git::is_clean(&lab.work())? {
        return Err(Error::Runner("work tree has uncommitted changes; commit a candidate first".into())); }
    Ok(()) }
fn verify_commit(repo: &Path, commit: &str) -> Result<()> {
    git::run(repo, &["cat-file", "-e", &format!("{commit}^{{commit}}")])?;
    Ok(()) }
#[derive(Debug)]
pub struct Corrected { pub generation: String,     pub base: String,     pub keep: Option<String>, }
pub fn correct(     spec_path: &Path,     lab_root: &Path,     request: &str,     grounds: &str,
) -> Result<Corrected> {
    let (mut spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let previous = state.current_generation.clone().ok_or_else(|| {
        Error::Runner(format!("{} is closed; correct needs an open generation", lab_root.display()))     })?;
    let keep = state.frontier.as_deref().and_then(|id| state.candidates.get(id))
        .filter(|candidate| candidate.generation == previous && candidate.status == CandidateStatus::Keep)
        .cloned();
    let (source, base, keep_id) = match &keep {
        Some(keep) => {
            if !lab.work().exists() {
                return Err(Error::Runner(format!(
                    "{} holds no work tree to continue from",
                    lab.work().display() ))); }
            verify_commit(&lab.work(), &keep.commit)?;
            (lab.archive(&previous).join("code"), keep.commit.clone(), Some(keep.id.clone())) }
        None => {
            let subject = lab.root().join("subject");
            let subject = std::fs::read_to_string(&subject)?.trim().to_string();
            let subject = PathBuf::from(subject);
            verify_commit(&subject, &spec.generation.base_commit)?;
            (subject, spec.generation.base_commit.clone(), None) }     };
    let code = lab.archive(&previous).join("code");
    if lab.work().exists() && code.exists() {
        return Err(Error::Runner(format!(
            "{} already holds the archived code; remove it before correcting",
            code.display() ))); }
    close(&lab, &mut state, &previous, CloseReason::Human)?;
    lab.append(&mut state, Event::new(EventBody::InstructionCorrected(
        harness_core::event::InstructionCorrected {
            grounds: grounds.to_string(),             request: request.to_string(),
        },
    ))?)?;
    let record = harness_core::log::load(&lab.events())?;
    let corrections = record.iter()
        .filter(|event| matches!(event.body, EventBody::InstructionCorrected(_)))
        .count();
    let used_tokens: u64 = record.iter()
        .filter_map(|event| match &event.body {
            EventBody::WorkerUsage(usage) => Some(usage.tokens_in.saturating_add(usage.tokens_out)),
            _ => None,         })
        .sum();
    let used_seconds: f64 = state.generations.values().map(|generation| generation.spent_seconds).sum();
    git::clone_at(&source, &lab.work(), &base)?;
    record_correction(&lab, corrections, request, grounds)?;
    let contract = std::fs::read(lab.root().join("task.md"))?;
    spec.acceptance = Some(crate::spec::AcceptanceSpec {     frozen_hash: hash::hash_parts(&[
        ("contract", &contract),
        ("correction", corrections.to_string().as_bytes()),
    ]),     });
    std::fs::write(lab.spec(), serde_json::to_vec_pretty(&spec)?)?;
    let (spec, spec_hash) = Spec::load(&lab.spec())?;
    let generation = format!("gen-{}", Uuid::new_v4().simple());
    let budget = harness_core::state::Budget {
        max_iterations: spec.generation.budget.max_iterations.saturating_sub(state.candidates.len() as u32),
        max_seconds: spec.generation.budget.max_seconds.saturating_sub(used_seconds.ceil() as u64),
        max_tokens: spec.generation.budget.max_tokens.saturating_sub(used_tokens),
        revision_cap: spec.generation.budget.revision_cap,     };
    lab.append(     &mut state,     Event::with_generation(     Some(generation.clone()),
        EventBody::GenerationOpened(GenerationOpened {
            id: generation.clone(),                 class: spec.generation.class, spec_hash,
            oracle_hash: hash::hash_parts(&[("oracle", &serde_json::to_vec(&spec.oracle)?)]),
            gate_hash: hash::hash_parts(&[("gate", &serde_json::to_vec(&spec.gate)?)]),
            base_commit: base.clone(),
            budget,                 scope: spec.generation.scope.clone(),
        }),     )?, )?;
    narrate(match &keep_id {     Some(keep) => format!("generation {} corrected from the keep {}", generation, keep),
        None => format!("generation {} corrected from the base commit {}", generation, base),     });
    Ok(Corrected { generation, base, keep: keep_id }) }
fn record_correction(lab: &Lab, corrections: usize, request: &str, grounds: &str) -> Result<()> {
    use std::io::Write;
    let path = lab.root().join("task.md");
    let at = OffsetDateTime::now_utc().format(&Rfc3339)?;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    write!(file, "\n## correct #{corrections} at {at}\n\n### request\n{request}\n\n### grounds\n{grounds}\n")?;
    Ok(()) }
#[cfg(test)]
mod tests {
    use super::*;
    use crate::git;
    use harness_core::state::{Budget, Scope};
    use std::fs;

    fn frontier_with(value: f64) -> State {
        let mut state = State::default();
        state.frontier = Some("cand-1".into());
        state.candidates.insert(
            "cand-1".into(),
            Candidate {
                id: "cand-1".into(),
                generation: "g1".into(),
                commit: "c".into(),
                parent: None,
                revises: None,
                status: CandidateStatus::Keep,
                metrics: vec![Metric { name: "ns".into(), value, unit: None, direction: Direction::Lower }],
                gate: None,
                baseline_epoch: None,
                seq: 0,
                failed_checks: vec![],
                review_notes: None,
            },
        );
        state
    }

    #[test]
    fn frontier_deviates_flags_a_far_slower_reading() {
        let state = frontier_with(80_000.0);
        let metrics = vec![Metric { name: "ns".into(), value: 396_724.0, unit: None, direction: Direction::Lower }];
        assert!(frontier_deviates(&state, &metrics));
    }

    #[test]
    fn frontier_deviates_accepts_a_consistent_reading() {
        let state = frontier_with(80_000.0);
        let metrics = vec![Metric { name: "ns".into(), value: 81_478.0, unit: None, direction: Direction::Lower }];
        assert!(!frontier_deviates(&state, &metrics));
    }

    #[test]
    fn frontier_deviates_ignores_unknown_metrics() {
        let state = frontier_with(80_000.0);
        let metrics = vec![Metric { name: "other".into(), value: 9_999_999.0, unit: None, direction: Direction::Lower }];
        assert!(!frontier_deviates(&state, &metrics));
    }

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("harness-ops-{}", Uuid::new_v4()))
    }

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
    const STUB_CMD: &str = concat!(
        "@echo off\r\n",
        "if \"%PROPOSER_MODE%\" == \"hold-stdin\" (\r\n",
        "  start /B \"\" cmd /D /Q /C \"ping -n 60 127.0.0.1 > nul\" >nul 2>&1\r\n",
        "  echo halve ms\r\n",
        "  exit /b 0\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"stray\" (\r\n",
        "  start /B \"\" cmd /D /Q /C \"ping -n 3 127.0.0.1 > nul & echo late > stray.txt & ping -n 60 127.0.0.1 > nul\" <nul >nul 2>&1\r\n",
        "  echo halve ms\r\n",
        "  exit /b 0\r\n",
        ")\r\n",
        "findstr \"^\" > \"%PROPOSER_PROMPT_COPY%\"\r\n",
        "if \"%PROPOSER_MODE%\" == \"fail\" exit /b 3\r\n",
        "if \"%PROPOSER_MODE%\" == \"none\" exit /b 0\r\n",
        "if \"%PROPOSER_MODE%\" == \"sleep\" ping -n 30 127.0.0.1 >nul\r\n",
        "if \"%PROPOSER_MODE%\" == \"final-report\" (\r\n",
        "  echo {\"schemaVersion\":1,\"spent\":\"probe spent\",\"unfinished\":\"probe unfinished\"} > final-report.json\r\n",
        "  ping -n 30 127.0.0.1 >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"giant-report\" (\r\n",
        "  echo {\"schemaVersion\":1,\"spent\":\"ggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggtail-marker\",\"unfinished\":\"probe unfinished\"} > final-report.json\r\n",
        "  ping -n 30 127.0.0.1 >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"oversized-report\" (\r\n",
        "  for /L %%i in (1,1,400) do echo {\"schemaVersion\":1,\"spent\":\"GGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGG\",\"unfinished\":\"probe unfinished\"} >> final-report.json\r\n",
        "  ping -n 30 127.0.0.1 >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"bad-report\" (\r\n",
        "  echo {broken > final-report.json\r\n",
        "  ping -n 30 127.0.0.1 >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"empty-report\" (\r\n",
        "  echo {\"schemaVersion\":1} > final-report.json\r\n",
        "  ping -n 30 127.0.0.1 >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"half-report\" (\r\n",
        "  echo {\"schemaVersion\":1,\"spent\":\"\",\"unfinished\":\"probe unfinished\"} > final-report.json\r\n",
        "  ping -n 30 127.0.0.1 >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"lenient-report\" (\r\n",
        "  echo {\"spent\":\"probe spent\",\"unfinished\":\"probe unfinished\",\"note\":\"lenient\"} > final-report.json\r\n",
        "  ping -n 30 127.0.0.1 >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"report-ok\" (\r\n",
        "  echo {\"schemaVersion\":1,\"spent\":\"probe spent\",\"unfinished\":\"probe unfinished\"} > final-report.json\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"slow\" (\r\n",
        "  ping -n 3 127.0.0.1 >nul\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"stage\" (\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        "  git add -A\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"stage-outside\" (\r\n",
        "  echo x > notes.txt\r\n",
        "  git add -A\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"move-head\" (\r\n",
        "  echo moved > moved.txt\r\n",
        "  git add moved.txt\r\n",
        "  git commit --quiet -m moved\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"repo-config\" (\r\n",
        "  echo [worker] ran = yes >> .git\\config\r\n",
        "  echo *.txt > .git\\info\\exclude\r\n",
        "  echo rem > .git\\hooks\\worker.cmd\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"nested\" (\r\n",
        "  mkdir nested\r\n",
        "  cd nested\r\n",
        "  git init --quiet\r\n",
        "  echo x > file.txt\r\n",
        "  cd ..\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"ignore\" (\r\n",
        "  echo hidden.txt > .gitignore\r\n",
        "  echo x > hidden.txt\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"ansi\" (\r\n",
        concat!("  echo \x1b[7m\x1b[0m\r\n", "  echo \x1b[31m halve \x1b[0m ms\x07\r\n",),
        "  copy /Y improved.json result.json >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"outside\" (\r\n",
        "  mkdir other 2>nul\r\n",
        "  echo x > notes.txt\r\n",
        "  echo y > other\\x.txt\r\n",
        "  exit /b 0\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"repair\" del broken\r\n",
        "if \"%PROPOSER_MODE%\" == \"improve\" copy /Y improved.json result.json >nul\r\n",
        "if \"%PROPOSER_MODE%\" == \"improve-twice\" (\r\n",
        "  findstr /C:\"\\\"value\\\":50\" result.json >nul\r\n",
        "  if errorlevel 1 ( copy /Y improved.json result.json >nul ) else ( copy /Y improved2.json result.json >nul )\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"regress\" copy /Y regress.json result.json >nul\r\n",
        "if \"%PROPOSER_MODE%\" == \"delete-task\" del \"%TASK_PATH%\"\r\n",
        "if \"%PROPOSER_MODE%\" == \"delete-task\" copy /Y improved.json result.json >nul\r\n",
        "if \"%PROPOSER_MODE%\" == \"broken-then-fixed\" (\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        "  findstr /C:\"## Earlier candidates\" \"%PROPOSER_PROMPT_COPY%\" >nul\r\n",
        "  if errorlevel 1 ( echo x > broken ) else ( del broken )\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"interp-present\" (\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        "  copy /Y interp-present.json interpretation.json >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"interp-downgrade\" (\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        "  copy /Y interp-downgrade.json interpretation.json >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"interp-21\" (\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        "  copy /Y interp-21.json interpretation.json >nul\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"interp-only\" (\r\n",
        "  copy /Y interp-present.json interpretation.json >nul\r\n",
        ")\r\n",
        "echo halve ms\r\n",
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
        fs::write(root.join("stub.cmd"), STUB_CMD).unwrap();
        fs::write(root.join("improved.json"), improved(50.0)).unwrap();
        fs::write(root.join("improved2.json"), improved(25.0)).unwrap();
        fs::write(root.join("regress.json"), improved(120.0)).unwrap();
        fs::write(
            root.join("interp-present.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 1,
                "assumptions": [{"claim": "probe assumption", "blast": ["src/lib.rs"]}],
                "decisions": [{
                    "decision": "probe decision",
                    "provenance": "ai-inferred",
                    "ref": null,
                    "alternatives": ["other"],
                    "whyNot": "no basis"
                }],
                "unresolved": [{"item": "probe unresolved"}],
                "objections": []
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("interp-downgrade.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 1,
                "assumptions": [],
                "decisions": [{
                    "decision": "probe decision",
                    "provenance": "human-confirmed",
                    "alternatives": ["other"],
                    "whyNot": "no basis"
                }],
                "unresolved": [],
                "objections": []
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("interp-21.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 1,
                "assumptions": (0..7)
                    .map(|index| serde_json::json!({"claim": format!("a{index:02}"), "blast": []}))
                    .collect::<Vec<_>>(),
                "decisions": (0..7)
                    .map(|index| serde_json::json!({
                        "decision": format!("d{index:02}"),
                        "provenance": "ai-inferred",
                        "alternatives": [],
                        "whyNot": ""
                    }))
                    .collect::<Vec<_>>(),
                "unresolved": (0..7)
                    .map(|index| serde_json::json!({"item": format!("u{index:02}")}))
                    .collect::<Vec<_>>(),
                "objections": []
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(root.join(".gitattributes"), "*.cmd text eol=crlf\n").unwrap();
        git::run(
            root,
            &[
                "add",
                "result.json",
                "oracle.cmd",
                "gate.cmd",
                "stub.cmd",
                "improved.json",
                "improved2.json",
                "regress.json",
                "interp-present.json",
                "interp-downgrade.json",
                "interp-21.json",
                ".gitattributes",
            ],
        )
        .unwrap();
        git::run(root, &["commit", "--quiet", "-m", "base"]).unwrap();
        git::head(root).unwrap()
    }

    fn write_spec(path: &Path, base: &str) {
        write_spec_with_iterations(path, base, 10);
    }

    fn write_spec_with_iterations(path: &Path, base: &str, max_iterations: u32) {
        write_spec_json(path, spec_json(base, max_iterations));
    }

    fn write_proposer_spec(path: &Path, base: &str, mode: &str, timeout_sec: u64) {
        write_proposer_spec_with_seconds(path, base, mode, timeout_sec, 60);
    }

    fn write_proposer_spec_with_seconds(
        path: &Path,
        base: &str,
        mode: &str,
        timeout_sec: u64,
        max_seconds: u64,
    ) {
        let mut spec = spec_json(base, 10);
        spec["generation"]["budget"]["maxSeconds"] = max_seconds.into();
        spec["proposer"] = serde_json::json!({
            "command": ["cmd", "/D", "/Q", "/C", "stub.cmd"],
            "timeoutSec": timeout_sec,
            "env": {
                "PROPOSER_MODE": mode,
                "PROPOSER_PROMPT_COPY": path.with_file_name("prompt-copy.txt").display().to_string(),
            }
        });
        write_spec_json(path, spec);
    }

    fn spec_json(base: &str, max_iterations: u32) -> serde_json::Value {
        serde_json::json!({
            "schemaVersion": 1,
            "generation": {
                "class": "tune",
                "baseCommit": base,
                "budget": {
                    "maxIterations": max_iterations,
                    "maxSeconds": 60,
                    "maxTokens": 1000,
                    "revisionCap": 2
                },
                "scope": { "universe": ["result.json", "broken"], "current": ["result.json"] }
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
        })
    }

    fn write_spec_json(path: &Path, spec: serde_json::Value) {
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

        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        assert_eq!(opened.base, base);
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!(state.generations[&opened.generation].baseline_epochs.len(), 0);

        let work = Lab::new(&lab).work();
        fs::write(
            work.join("result.json"),
            r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":50.0,"direction":"lower"}]}"#,
        )
        .unwrap();
        let candidate = git::commit_all(&work, "halve ms").unwrap().unwrap();

        let evaluation = evaluate(&spec_path, &lab, Some(&candidate)).unwrap();
        assert_eq!(evaluation.verdict, Verdict::Keep);
        assert_eq!(evaluation.closed, None);

        let promoted = promote(&spec_path, &lab, &subject, false).unwrap();
        assert_eq!(promoted, candidate);
        assert_eq!(git::head(&subject).unwrap(), candidate);
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        let archived = Lab::new(&lab).archive(&opened.generation).join("code");
        assert!(archived.join(".git").exists());
        assert!(!Lab::new(&lab).work().exists());

        fs::write(subject.join("result.json"), improved(40.0)).unwrap();
        let advanced = git::commit_all(&subject, "advance outside the loop").unwrap().unwrap();
        write_spec(&spec_path, &advanced);
        fs::rename(&archived, Lab::new(&lab).work()).unwrap();
        let reopened = init(&spec_path, &lab, &subject, None).unwrap();
        assert_ne!(reopened.generation, opened.generation);
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.generations.len(), 2);
        assert_eq!(state.current_generation.as_deref(), Some(reopened.generation.as_str()));
        assert_eq!(state.frontier, None);
        assert_eq!(git::head(&Lab::new(&lab).work()).unwrap(), advanced);
        assert!(archived.join(".git").exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_closed_generation_promotes_from_its_archive() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        let candidate = git::commit_all(&work, "halve ms").unwrap().unwrap();
        let evaluation = evaluate(&spec_path, &lab, Some(&candidate)).unwrap();
        assert_eq!(evaluation.verdict, Verdict::Keep);
        let closed = close_generation(&lab).unwrap();
        assert_eq!(closed.generation, opened.generation);
        assert!(!Lab::new(&lab).work().exists());

        let promoted = promote(&spec_path, &lab, &subject, false).unwrap();
        assert_eq!(promoted, candidate);
        assert_eq!(git::head(&subject).unwrap(), candidate);
        assert_eq!(git::run(&subject, &["status", "--porcelain"]).unwrap(), "");
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        assert_eq!(state.generations[&opened.generation].status, GenerationStatus::Closed);
        assert_eq!(state.generations[&opened.generation].close_reason, Some(CloseReason::Human));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn close_writes_the_retro_that_a_manual_run_reproduces() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        let _opened = init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        let candidate = git::commit_all(&work, "halve ms").unwrap().unwrap();
        let evaluation = evaluate(&spec_path, &lab, Some(&candidate)).unwrap();
        assert_eq!(evaluation.verdict, Verdict::Keep);
        close_generation(&lab).unwrap();

        let retro_path = Lab::new(&lab).root().join("retro.md");
        let automatic = fs::read(&retro_path).unwrap();
        let json = crate::retro::run(Lab::new(&lab).root(), None).unwrap();
        assert_eq!(fs::read(&retro_path).unwrap(), automatic);
        assert!(String::from_utf8(automatic).unwrap().contains(&json));
        let report = crate::report::report(&lab).unwrap();
        let generation = report.generation.unwrap();
        assert_eq!(generation.retro_failed, None);
        assert_eq!(generation.close_reason.as_deref(), Some("human"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_closed_generation_without_a_keep_refuses() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();
        let evaluation = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(evaluation.verdict, Verdict::RejectMetric);
        close_generation(&lab).unwrap();

        let error = promote(&spec_path, &lab, &subject, false).unwrap_err().to_string();
        assert!(error.contains("keep"), "{error}");
        assert_eq!(git::head(&subject).unwrap(), base);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_keep_with_a_failing_check_awaits_a_revision() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let _base = subject_repo(&subject);
        fs::write(
            subject.join("oracle.cmd"),
            concat!(
                "@echo off\r\n",
                "copy /Y result.json \"%LAB_RESULT_FILE%\" >nul\r\n",
                "if exist noisy.flag echo FAIL guard_tests flaky-noise\r\n",
            ),
        )
        .unwrap();
        git::run(&subject, &["add", "oracle.cmd"]).unwrap();
        git::run(&subject, &["commit", "--quiet", "--amend", "--no-edit"]).unwrap();
        let base = git::head(&subject).unwrap();
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        fs::write(work.join("noisy.flag"), "on").unwrap();
        let candidate = git::commit_all(&work, "halve ms").unwrap().unwrap();

        let evaluation = evaluate(&spec_path, &lab, Some(&candidate)).unwrap();
        assert_eq!(evaluation.verdict, Verdict::Revise);
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.frontier.is_none());
        assert_eq!(awaiting_revision(&state, &opened.generation).len(), 1);

        let revised = { fs::remove_file(work.join("noisy.flag")).unwrap();
            fs::write(work.join("result.json"), improved(45.0)).unwrap();
            git::commit_all(&work, "halve ms again").unwrap().unwrap() };
        let revision = revise(&spec_path, &lab, Some(&revised), None).unwrap();
        assert_eq!(revision.verdict, Verdict::Keep);
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(awaiting_revision(&state, &opened.generation).len(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stop_rules_and_human_close_archive_the_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec_with_iterations(&spec_path, &base, 2);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();

        let first = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!((first.verdict, first.closed), (Verdict::RejectMetric, None));
        let last = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(last.closed, Some(CloseReason::Budget));

        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        assert_eq!(state.generations[&opened.generation].close_reason, Some(CloseReason::Budget));
        assert!(Lab::new(&lab).archive(&opened.generation).join("code").exists());
        assert!(!Lab::new(&lab).work().exists());
        let error = evaluate(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("no generation is open"), "{error}");

        let reopened = init(&spec_path, &lab, &subject, None).unwrap();
        let closed = close_generation(&lab).unwrap();
        assert_eq!((closed.generation, closed.reason), (reopened.generation, CloseReason::Human));
        assert!(closed.archive.join("code").exists());

        fs::remove_dir_all(root).unwrap();
    }

    fn improved(ms: f64) -> String {
        format!(r#"{{"schemaVersion":1,"metrics":[{{"name":"ms","value":{ms},"direction":"lower"}}]}}"#)
    }

    #[test]
    fn archive_excludes_build_artifacts() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        let candidate = git::commit_all(&work, "halve ms").unwrap().unwrap();
        let evaluation = evaluate(&spec_path, &lab, Some(&candidate)).unwrap();
        assert_eq!(evaluation.verdict, Verdict::Keep);

        fs::create_dir_all(work.join("target").join("debug")).unwrap();
        fs::write(work.join("target").join("debug").join("binary"), "junk").unwrap();
        fs::create_dir_all(work.join("node_modules").join("left-pad")).unwrap();
        fs::write(work.join("node_modules").join("left-pad").join("index.js"), "junk").unwrap();

        let closed = close_generation(&lab).unwrap();
        let code = closed.archive.join("code");
        assert!(code.join(".git").exists(), "the close keeps the source");
        assert!(code.join("result.json").is_file(), "the close keeps the source");
        assert!(!code.join("target").exists(), "the archive holds a cargo target");
        assert!(!code.join("node_modules").exists(), "the archive holds node_modules");

        let promoted = promote(&spec_path, &lab, &subject, false).unwrap();
        assert_eq!(promoted, candidate);
        assert_eq!(git::head(&subject).unwrap(), candidate);
        fs::remove_dir_all(root).unwrap();
    }

    fn days_ago(days: i64) -> OffsetDateTime { OffsetDateTime::now_utc() - Duration::days(days) }
    fn lab_event(generation: &str, at: OffsetDateTime, body: EventBody) -> Event {
        let mut event = Event::with_generation(Some(generation.to_string()), body).unwrap();
        event.at = at.format(&Rfc3339).unwrap();
        event }
    fn lab_opened(id: &str, at: OffsetDateTime) -> Event {
        lab_event(id, at, EventBody::GenerationOpened(GenerationOpened {
            id: id.into(), class: TransformClass::Tune, spec_hash: "s".into(), oracle_hash: "o".into(),
            gate_hash: "g".into(), base_commit: "abc".into(), budget: Budget::default(), scope: Scope::default(), })) }
    fn lab_closed(id: &str, at: OffsetDateTime) -> Event {
        lab_event(id, at, EventBody::GenerationClosed(GenerationClosed { reason: CloseReason::Human })) }
    fn lab_events(lab: &Path, events: &[Event]) { for event in events {
        harness_core::log::append(&lab.join("events.jsonl"), event).unwrap(); } }
    fn prune_lab(parent: &Path, name: &str) -> PathBuf {
        let lab = parent.join(".harness").join("labs").join(name);
        fs::create_dir_all(&lab).unwrap();
        fs::write(lab.join("spec.json"), "{}").unwrap();
        lab }
    fn prune_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let parent = root.join("parent");
        let stale = prune_lab(&parent, "stale");
        let fresh = prune_lab(&parent, "fresh");
        let running = prune_lab(&parent, "running");
        let recent = OffsetDateTime::now_utc();
        fs::create_dir_all(stale.join("archive").join("gen-stale").join("code")).unwrap();
        fs::write(stale.join("archive").join("gen-stale").join("code").join("file.txt"), "hello").unwrap();
        lab_events(&stale, &[lab_opened("gen-stale", days_ago(30)), lab_closed("gen-stale", days_ago(30))]);
        fs::create_dir_all(fresh.join("archive").join("gen-fresh").join("code")).unwrap();
        fs::write(fresh.join("archive").join("gen-fresh").join("code").join("file.txt"), "hello").unwrap();
        lab_events(&fresh, &[lab_opened("gen-fresh", recent), lab_closed("gen-fresh", recent)]);
        fs::create_dir_all(running.join("archive").join("gen-old").join("code")).unwrap();
        fs::write(running.join("archive").join("gen-old").join("code").join("file.txt"), "hello").unwrap();
        fs::create_dir_all(running.join("work")).unwrap();
        fs::write(running.join("work").join("live.txt"), "live").unwrap();
        lab_events(&running, &[
            lab_opened("gen-old", days_ago(100)), lab_closed("gen-old", days_ago(100)),
            lab_opened("gen-open", days_ago(1)) ]);
        let stray = parent.join(".harness").join("labs").join("notalab");
        fs::create_dir_all(stray.join("archive").join("gen-x")).unwrap();
        fs::write(stray.join("archive").join("gen-x").join("keep.txt"), "keep").unwrap();
        (stale, fresh, running) }

    #[test]
    fn prune_removes_closed_labs() {
        let root = temp_dir();
        let parent = root.join("parent");
        let (stale, fresh, running) = prune_fixture(&root);

        let kept = prune_labs(&parent, 60, false).unwrap();
        assert_eq!(kept.older_than_days, 60);
        assert!(kept.entries.is_empty(), "a wider cutoff keeps the month-old archive");
        assert!(stale.join("archive").join("gen-stale").join("code").join("file.txt").exists());

        let report = prune_labs(&parent, 14, false).unwrap();
        assert_eq!(report.entries.len(), 1);
        let entry = &report.entries[0];
        assert_eq!((entry.lab.as_str(), entry.generation.as_str()), ("stale", "gen-stale"));
        assert_eq!(entry.bytes, 5);
        assert_eq!(report.bytes, 5);
        assert!(!report.dry_run);
        assert!(!stale.join("archive").join("gen-stale").exists());
        assert!(stale.join("spec.json").exists());
        assert!(stale.join("events.jsonl").exists());
        assert!(fresh.join("archive").join("gen-fresh").join("code").join("file.txt").exists());
        assert!(running.join("archive").join("gen-old").join("code").join("file.txt").exists());
        assert!(running.join("work").join("live.txt").exists());
        let stray = parent.join(".harness").join("labs").join("notalab");
        assert!(stray.join("archive").join("gen-x").join("keep.txt").exists());

        let again = prune_labs(&parent, 14, false).unwrap();
        assert!(again.entries.is_empty());
        assert_eq!(again.bytes, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prune_keeps_open_labs_and_recent() {
        let root = temp_dir();
        let parent = root.join("parent");
        let (stale, fresh, running) = prune_fixture(&root);

        let report = prune_labs(&parent, 14, true).unwrap();
        assert!(report.dry_run);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].bytes, 5);
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"dryRun\":true"), "{json}");
        assert!(json.contains("\"lab\":\"stale\""), "{json}");
        assert!(json.contains("\"generation\":\"gen-stale\""), "{json}");
        assert!(json.contains("\"archive\":"), "{json}");
        assert!(json.contains("\"bytes\":5"), "{json}");
        assert!(stale.join("archive").join("gen-stale").join("code").join("file.txt").exists());
        assert!(fresh.join("archive").join("gen-fresh").join("code").join("file.txt").exists());
        assert!(running.join("archive").join("gen-old").join("code").join("file.txt").exists());

        let code = crate::cli::prune_command(&[parent.display().to_string()]).unwrap();
        assert_eq!(code, std::process::ExitCode::SUCCESS);
        assert!(!stale.join("archive").join("gen-stale").exists());
        assert!(fresh.join("archive").join("gen-fresh").join("code").join("file.txt").exists());
        assert!(running.join("archive").join("gen-old").join("code").join("file.txt").exists());
        assert!(running.join("work").join("live.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gate_failure_is_revised_until_the_cap() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        fs::write(work.join("broken"), "").unwrap();
        git::commit_all(&work, "halve ms but break the gate").unwrap().unwrap();
        let original = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(original.verdict, Verdict::Revise);

        let tip = git::head(&work).unwrap();
        git::run(&work, &["checkout", "--quiet", "--detach", "HEAD~1"]).unwrap();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        let stray = git::commit_all(&work, "made from the base").unwrap().unwrap();
        let error = revise(&spec_path, &lab, Some(&stray), None).unwrap_err().to_string();
        assert!(error.contains("is not a descendant of"), "{error}");
        git::run(&work, &["checkout", "--quiet", "--detach", &tip]).unwrap();

        let mut previous = original.candidate.clone();
        for (attempt, expected) in [(1, Verdict::Revise), (2, Verdict::RejectGate)] {
            fs::write(work.join("result.json"), improved(50.0 - attempt as f64)).unwrap();
            let commit = git::commit_all(&work, "still broken").unwrap().unwrap();
            let evaluation = revise(&spec_path, &lab, Some(&commit), None).unwrap();
            assert_eq!(evaluation.verdict, expected);
            let state = Lab::new(&lab).state().unwrap();
            let candidate = &state.candidates[&evaluation.candidate];
            assert_eq!(state.revision_depth(&candidate.id), attempt);
            assert_eq!(
                (candidate.parent.clone(), candidate.revises.clone()),
                (Some(previous.clone()), Some(previous.clone()))
            );
            previous = evaluation.candidate;
        }
        let error = revise(&spec_path, &lab, None, None).unwrap_err().to_string();
        assert!(error.contains("no candidate awaits a revision"), "{error}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn revision_that_repairs_the_gate_is_kept() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        fs::write(work.join("broken"), "").unwrap();
        git::commit_all(&work, "halve ms but break the gate").unwrap().unwrap();
        let original = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(original.verdict, Verdict::Revise);

        fs::remove_file(work.join("broken")).unwrap();
        let commit = git::commit_all(&work, "repair the gate").unwrap().unwrap();
        let revision = revise(&spec_path, &lab, Some(&commit), None).unwrap();
        assert_eq!(revision.verdict, Verdict::Keep);
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.frontier.as_deref(), Some(revision.candidate.as_str()));
        let candidate = &state.candidates[&revision.candidate];
        assert_eq!(candidate.revises.as_deref(), Some(original.candidate.as_str()));
        assert_eq!(candidate.parent.as_deref(), Some(original.candidate.as_str()));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn open_generation_requires_a_log() {
        let state = State::default();
        assert!(open_generation(&state).is_err());
    }

    #[test]
    fn propose_runs_the_worker_and_records_its_edits() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let proposal = propose(&spec_path, &lab, Some(&task)).unwrap();
        let lab = Lab::new(&lab);
        assert_eq!(proposal.verdict, Verdict::Keep);
        assert_eq!((proposal.reason, proposal.closed), (None, None));
        assert!(proposal.candidate.starts_with("cand-"));
        assert_eq!(proposal.prompt, lab.worker(&proposal.candidate).join("prompt.md"));
        assert_eq!(git::head(&lab.work()).unwrap(), proposal.commit);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert_eq!(
            git::run(&lab.work(), &["log", "-1", "--format=%an <%ae> | %cn <%ce> | %s"]).unwrap(),
            "harness <harness@localhost> | harness <harness@localhost> | halve ms"
        );
        assert_eq!(
            fs::read_to_string(lab.worker(&proposal.candidate).join("stdout.txt")).unwrap(),
            "halve ms\r\n"
        );
        let state = lab.state().unwrap();
        let candidate = &state.candidates[&proposal.candidate];
        assert_eq!((candidate.parent.clone(), candidate.revises.clone()), (None, None));
        assert_eq!((candidate.commit.as_str(), candidate.seq), (proposal.commit.as_str(), 1));
        assert_eq!(state.frontier.as_deref(), Some(proposal.candidate.as_str()));

        let prompt = fs::read_to_string(&proposal.prompt).unwrap();
        assert!(prompt.starts_with(&format!(
            "# Candidate {}\nWork directory: {}\nMetric: ms (lower is better)\nBaseline: ms=100.0\nWorker started at ",
            proposal.candidate,
            lab.work().display()
        )), "{prompt}");
        assert!(prompt.contains(&format!(
            "\nYou may edit only: result.json\nDo not run git; the harness commits for you.\nCommit subject: one Japanese sentence saying what changed\n(例: 「epg example を examples/epg に追加する」)。結果報告・点数(12/12 など)・完了宣言は書かない。\nSubject file: {}\n\n## Task\nMake it fast.\n",
            lab.worker(&proposal.candidate).join("subject.txt").display()
        )), "{prompt}");
        let received = fs::read_to_string(root.join("prompt-copy.txt")).unwrap();
        assert_eq!(received.replace("\r\n", "\n"), prompt);

        write_proposer_spec(&spec_path, &base, "regress", 30);
        let second = propose(&spec_path, lab.root(), None).unwrap();
        assert_eq!(second.verdict, Verdict::RejectMetric);
        let prompt = fs::read_to_string(&second.prompt).unwrap();
        assert!(
            prompt.contains(&format!(
                "\n## Earlier candidates\n- 1 {} keep ms=50.0\n\n## 解釈申告の義務",
                proposal.candidate
            )),
            "{prompt}"
        );
        let state = lab.state().unwrap();
        assert_eq!(state.candidates[&second.candidate].parent.as_deref(), Some(proposal.candidate.as_str()));

        fs::remove_dir_all(root).unwrap();
    }

    fn last_proposed(lab: &Lab) -> CandidateProposed {
        let events = harness_core::log::load(&lab.events()).unwrap();
        events.into_iter().rev().find_map(|event| match event.body {
            EventBody::CandidateProposed(payload) => Some(payload),
            _ => None,
        }).unwrap()
    }

    #[test]
    fn propose_records_interp_disclosure_and_keeps_it_out_of_the_commit() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "interp-present", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        let proposal = propose(&spec_path, &lab, None).unwrap();
        let lab = Lab::new(&lab);
        let expected: serde_json::Value =
            serde_json::from_slice(&fs::read(subject.join("interp-present.json")).unwrap()).unwrap();
        let payload = last_proposed(&lab);
        let interpretation = payload.interpretation.as_ref().expect("interpretation");
        assert_eq!(interpretation.status, "present");
        assert!(interpretation.notes.is_empty(), "{:?}", interpretation.notes);
        assert_eq!(interpretation.disclosure.as_ref(), Some(&expected));
        assert!(!lab.work().join("interpretation.json").exists());
        let listed = git::run(&lab.work(), &["show", "--name-only", "--format=", &proposal.commit]).unwrap();
        assert!(!listed.lines().any(|line| line.trim() == "interpretation.json"), "{listed}");
        let stored = git::run(&lab.work(), &["cat-file", "-e", &format!("{}:interpretation.json", proposal.commit)]);
        assert!(stored.is_err(), "{stored:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_records_missing_interp_when_the_worker_writes_none() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        propose(&spec_path, &lab, None).unwrap();
        let lab = Lab::new(&lab);
        let payload = last_proposed(&lab);
        let interpretation = payload.interpretation.as_ref().expect("interpretation");
        assert_eq!(interpretation.status, "missing");
        assert!(interpretation.notes.is_empty(), "{:?}", interpretation.notes);
        assert!(interpretation.disclosure.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_downgrades_human_confirmed_without_ref_in_notes_only() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "interp-downgrade", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        propose(&spec_path, &lab, None).unwrap();
        let lab = Lab::new(&lab);
        let expected: serde_json::Value =
            serde_json::from_slice(&fs::read(subject.join("interp-downgrade.json")).unwrap()).unwrap();
        let payload = last_proposed(&lab);
        let interpretation = payload.interpretation.as_ref().expect("interpretation");
        assert_eq!(interpretation.status, "present");
        assert!(
            interpretation.notes.iter().any(|note| note.contains("ai-inferred") && note.contains("格下げ")),
            "{:?}",
            interpretation.notes
        );
        assert_eq!(interpretation.disclosure.as_ref(), Some(&expected));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_marks_interp_with_21_items_invalid_schema() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "interp-21", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let lab = Lab::new(&lab);
        let payload = last_proposed(&lab);
        let interpretation = payload.interpretation.as_ref().expect("interpretation");
        assert_eq!(interpretation.status, "invalid-schema");
        assert!(
            interpretation.notes.iter().any(|note| note.contains("20")),
            "{:?}",
            interpretation.notes
        );
        assert!(interpretation.disclosure.is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_interp_handles_every_schema_outcome_and_removes_the_file() {
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        let missing = inspect_interpretation(&root);
        assert_eq!((missing.status.as_str(), missing.notes.len(), missing.disclosure.is_none()), ("missing", 0, true));

        let path = root.join("interpretation.json");
        fs::write(&path, r#"{"schemaVersion":1}"#).unwrap();
        let minimal = inspect_interpretation(&root);
        assert_eq!(minimal.status, "present");
        assert!(minimal.notes.is_empty(), "{:?}", minimal.notes);
        assert!(minimal.disclosure.is_some());
        assert!(!path.exists());

        fs::write(&path, "{broken").unwrap();
        let broken = inspect_interpretation(&root);
        assert_eq!(broken.status, "invalid-schema");
        assert!(!broken.notes.is_empty());
        assert!(broken.disclosure.is_none());
        assert!(!path.exists());

        let malformed = serde_json::json!({
            "schemaVersion": 1,
            "assumptions": [{"claim": "a\nb\nc\nd", "blast": []}],
            "decisions": [{
                "decision": "d",
                "provenance": "guessed",
                "alternatives": "x",
                "whyNot": "y"
            }],
            "unresolved": [{"item": "u"}],
            "objections": [{"claim": "c", "counterexample": "e"}]
        });
        fs::write(&path, serde_json::to_vec(&malformed).unwrap()).unwrap();
        let invalid = inspect_interpretation(&root);
        assert_eq!(invalid.status, "invalid-schema");
        assert!(invalid.notes.iter().any(|note| note.contains("assumptions[0]")), "{:?}", invalid.notes);
        assert!(invalid.notes.iter().any(|note| note.contains("provenance")), "{:?}", invalid.notes);
        assert_eq!(invalid.disclosure, Some(malformed));
        assert!(!path.exists());

        fs::write(&path, r#"{"schemaVersion":1,"assumptions":[],"decisions":[],"unresolved":[],"objections":[]}"#).unwrap();
        let empty = inspect_interpretation(&root);
        assert_eq!(empty.status, "present");
        assert!(empty.notes.is_empty());
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_interp_downgrades_human_confirmed_without_ref() {
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        let path = root.join("interpretation.json");
        let raw = serde_json::json!({
            "schemaVersion": 1,
            "decisions": [{
                "decision": "d",
                "provenance": "human-confirmed",
                "ref": "  ",
                "alternatives": [],
                "whyNot": "n"
            }]
        });
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let result = inspect_interpretation(&root);
        assert_eq!(result.status, "present");
        assert!(result.notes.iter().any(|note| note.contains("ai-inferred")), "{:?}", result.notes);
        assert_eq!(result.disclosure, Some(raw));
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_refuses_when_the_worker_only_wrote_interp() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "interp-only", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker left no changes"), "{error}");
        assert!(!error.contains("out of scope"), "{error}");
        assert!(git::is_clean(&Lab::new(&lab).work()).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_refuses_and_leaves_the_tree_at_the_parent() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("spec has no proposer block"), "{error}");
        assert!(!Lab::new(&lab).root().join("worker").exists());

        for (index, (mode, timeout_sec, expected)) in [
            ("fail", 30, "worker exited with code 3"),
            ("none", 30, "worker left no changes"),
            ("outside", 30, "worker edited out of scope: notes.txt, other/x.txt"),
            ("sleep", 1, "worker timed out after 1s"),
        ]
        .into_iter()
        .enumerate()
        {
            write_proposer_spec(&spec_path, &base, mode, timeout_sec);
            let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
            assert!(error.contains(expected), "{mode}: {error}");
            let lab = Lab::new(&lab);
            let state = lab.state().unwrap();
            assert!(state.candidates.is_empty(), "{mode}");
            assert_eq!(git::head(&lab.work()).unwrap(), base, "{mode}");
            assert!(git::is_clean(&lab.work()).unwrap(), "{mode}");
            assert!(!lab.work().join("notes.txt").exists(), "{mode}");
            assert!(!lab.work().join("other").exists(), "{mode}");
            assert_eq!(fs::read_dir(lab.root().join("worker")).unwrap().count(), index + 1, "{mode}");
        }

        fs::remove_dir_all(root).unwrap();
    }

    fn assert_refused(mode: &str, timeout_sec: u64, message: &str) {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, mode, timeout_sec);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, message);
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert!(state.candidates.is_empty());
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("notes.txt").exists());
        assert!(!lab.work().join("other").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_refuses_a_failed_worker_with_the_message_alone() {
        assert_refused("fail", 30, "worker exited with code 3");
    }

    #[test]
    fn propose_refuses_a_hanging_worker_with_the_message_alone() {
        assert_refused("sleep", 1, "worker timed out after 1s");
    }

    #[test]
    fn propose_refuses_a_worker_without_changes_with_the_message_alone() {
        assert_refused("none", 30, "worker left no changes");
    }

    #[test]
    fn propose_refuses_out_of_scope_edits_with_the_message_alone() {
        assert_refused("outside", 30, "worker edited out of scope: notes.txt, other/x.txt");
    }

    #[test]
    fn propose_lists_staged_changes_and_names_a_staged_out_of_scope_file() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "stage", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let lab = Lab::new(&lab);
        assert_eq!(git::head(&lab.work()).unwrap(), proposal.commit);
        assert!(git::is_clean(&lab.work()).unwrap());
        let frontier = proposal.commit;

        write_proposer_spec(&spec_path, &base, "stage-outside", 30);
        let error = propose(&spec_path, lab.root(), None).unwrap_err().to_string();
        assert_eq!(error, "worker edited out of scope: notes.txt");
        let lab = Lab::new(lab.root());
        assert_eq!(git::head(&lab.work()).unwrap(), frontier);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("notes.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_refuses_a_worker_that_moved_head() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "move-head", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "worker moved HEAD");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert!(state.candidates.is_empty());
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("moved.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_refuses_a_worker_that_edits_the_repository_and_restores_it() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "repo-config", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let before = git::snapshot_repo(&Lab::new(&lab).work()).unwrap();
        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "worker edited the repository's configuration");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert!(state.candidates.is_empty());
        assert_eq!(git::snapshot_repo(&lab.work()).unwrap(), before);
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_discards_nested_repositories_and_ignored_files() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        for (mode, leftover) in [("nested", "nested"), ("ignore", "hidden.txt")] {
            write_proposer_spec(&spec_path, &base, mode, 30);
            let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
            assert!(error.starts_with("worker edited out of scope"), "{mode}: {error}");
            let lab = Lab::new(&lab);
            assert_eq!(git::head(&lab.work()).unwrap(), base, "{mode}");
            assert!(git::is_clean(&lab.work()).unwrap(), "{mode}");
            assert!(!lab.work().join(leftover).exists(), "{mode}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_reaps_a_grandchild_that_holds_stdin() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "hold-stdin", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, format!("Make it fast.\n{}\n", "x".repeat(120_000))).unwrap();

        let started = std::time::Instant::now();
        let error = propose(&spec_path, &lab, Some(&task)).unwrap_err().to_string();
        assert_eq!(error, "worker left no changes");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "the run took {:?}",
            started.elapsed()
        );
        let lab = Lab::new(&lab);
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_reaps_a_grandchild_that_keeps_editing_the_tree() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "stray", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "worker edited out of scope: stray.txt");
        let lab = Lab::new(&lab);
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("stray.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_takes_a_plain_text_subject() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "ansi", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let lab = Lab::new(&lab);
        assert_eq!(git::run(&lab.work(), &["log", "-1", "--format=%s"]).unwrap(), "halve ms");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_records_the_candidate_when_the_budget_runs_out_during_the_run() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec_with_seconds(&spec_path, &base, "slow", 30, 2);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        assert_eq!(proposal.closed, Some(CloseReason::Budget));
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert!(state.candidates.contains_key(&proposal.candidate));
        assert_eq!(state.frontier.as_deref(), Some(proposal.candidate.as_str()));
        assert!(state.current_generation.is_none());
        assert_eq!(state.generations[&opened.generation].close_reason, Some(CloseReason::Budget));
        assert!(lab.archive(&opened.generation).join("code").exists());
        assert!(!lab.work().exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_refuses_a_missing_or_broken_proposer_block_with_the_message_alone() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        for (proposer, message) in [
            (None, "spec has no proposer block"),
            (Some(serde_json::json!({ "command": [] })), "proposer.command is empty"),
            (
                Some(serde_json::json!({ "command": ["worker"], "timeoutSec": 0 })),
                "proposer.timeoutSec must be positive",
            ),
        ] {
            let mut spec = spec_json(&base, 10);
            if let Some(proposer) = proposer {
                spec["proposer"] = proposer;
            }
            write_spec_json(&spec_path, spec);
            assert_eq!(propose(&spec_path, &lab, None).unwrap_err().to_string(), message);
        }
        let lab = Lab::new(&lab);
        assert!(lab.state().unwrap().candidates.is_empty());
        assert!(!lab.root().join("worker").exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_revises_the_candidate_awaiting_revision() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        fs::write(work.join("broken"), "").unwrap();
        git::commit_all(&work, "halve ms but break the gate").unwrap();
        let original = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(original.verdict, Verdict::Revise);

        write_proposer_spec(&spec_path, &base, "repair", 30);
        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let candidate = &state.candidates[&proposal.candidate];
        assert_eq!(
            (candidate.parent.clone(), candidate.revises.clone()),
            (Some(original.candidate.clone()), Some(original.candidate.clone()))
        );
        assert_eq!(
            git::run(&lab.work(), &["rev-parse", "HEAD~1"]).unwrap(),
            state.candidates[&original.candidate].commit
        );
        assert!(!lab.work().join("broken").exists());
        assert_eq!(state.frontier.as_deref(), Some(proposal.candidate.as_str()));
        let prompt = fs::read_to_string(&proposal.prompt).unwrap();
        assert!(prompt.contains(&format!(
            "\n## Earlier candidates\n- 1 {} revise ms=50.0\n\n## Revision\nRevises: {}\nGate failures:\nbroken marker present\n\n## 解釈申告の義務\n",
            original.candidate, original.candidate
        )), "{prompt}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_refuses_when_two_candidates_await_revision() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        for ms in [50.0, 60.0] {
            git::run(&work, &["checkout", "--quiet", "--detach", &base]).unwrap();
            fs::write(work.join("result.json"), improved(ms)).unwrap();
            fs::write(work.join("broken"), "").unwrap();
            git::commit_all(&work, "halve ms but break the gate").unwrap();
            assert_eq!(evaluate(&spec_path, &lab, None).unwrap().verdict, Verdict::Revise);
        }

        write_proposer_spec(&spec_path, &base, "repair", 30);
        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("2 candidates await a revision; name one with --revises"), "{error}");
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.candidates.len(), 2);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn init_refuses_a_baseline_that_meets_the_target() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec_json(&spec_path, {
            let mut spec = spec_json(&base, 10);
            spec["objective"]["target"] = 100.0.into();
            spec
        });
        let error = init(&spec_path, &lab, &subject, None).unwrap_err().to_string();
        assert!(error.contains("objective.target 100"), "{error}");

        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        assert!(state.generations.is_empty());
        assert!(!Lab::new(&lab).work().exists());

        write_spec_json(&spec_path, {
            let mut spec = spec_json(&base, 10);
            spec["objective"]["target"] = 50.0.into();
            spec
        });
        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!(state.generations.len(), 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_kept_candidate_at_the_target_closes_the_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec_json(&spec_path, {
            let mut spec = spec_json(&base, 2);
            spec["objective"]["target"] = 50.0.into();
            spec
        });
        init(&spec_path, &lab, &subject, None).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        fs::write(work.join("broken"), "").unwrap();
        git::commit_all(&work, "at the target but broken").unwrap().unwrap();
        let evaluated = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(evaluated.verdict, Verdict::Revise);
        assert_eq!(evaluated.closed, None);
        assert!(Lab::new(&lab).state().unwrap().current_generation.is_some());

        fs::remove_file(work.join("broken")).unwrap();
        let repair = git::commit_all(&work, "repair the gate").unwrap().unwrap();
        let revised = revise(&spec_path, &lab, Some(&repair), None).unwrap();
        assert_eq!(revised.verdict, Verdict::Keep);
        assert_eq!(revised.closed, Some(CloseReason::Target));
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        assert_eq!(state.candidates[&evaluated.candidate].status, CandidateStatus::Revise);
        assert_eq!(state.frontier.as_deref(), Some(revised.candidate.as_str()));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loop_stops_for_a_closed_or_missing_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let fresh = root.join("fresh-lab");
        let run = loop_propose(&spec_path, &fresh, &task, None, 0, None).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Closed, 0));
        assert!(run.generation.is_none() && run.results.is_empty() && run.closed.is_none());

        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        close_generation(&lab).unwrap();
        let run = loop_propose(&spec_path, &lab, &task, None, 0, None).unwrap();
        assert_eq!(run.generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Closed, 0));
        assert!(run.results.is_empty());
        assert_eq!(run.closed, Some(CloseReason::Human));

        let missing = root.join("no-such-task.md");
        let error = loop_propose(&spec_path, &lab, &missing, None, 0, None).unwrap_err().to_string();
        assert!(error.contains(missing.display().to_string().as_str()), "{error}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_loop_opens_the_next_generation_from_the_keep() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve-twice", 30);
        let mut spec: serde_json::Value = serde_json::from_slice(&fs::read(&spec_path).unwrap()).unwrap();
        spec["generation"]["budget"]["maxIterations"] = 1.into();
        write_spec_json(&spec_path, spec);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(2), 0, None).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 2));
        assert_eq!(run.closed, None);
        assert_eq!(run.results.len(), 2);
        assert_eq!(run.results[0]["verdict"], "keep");
        assert_eq!(run.results[1]["verdict"], "keep", "{:?}", run.results[1]);
        let _first = run.results[0]["candidate"].as_str().unwrap();
        let second = run.results[1]["candidate"].as_str().unwrap();
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let next = run.generation.clone().unwrap();
        assert_ne!(next.as_str(), opened.generation.as_str());
        assert_eq!(state.current_generation.as_deref(), Some(next.as_str()));
        assert_eq!(state.generations.len(), 3);
        assert_eq!(state.generations[&opened.generation].close_reason, Some(CloseReason::Budget));
        let closed_second = state.generations.values().find(|generation| {
            generation.id != opened.generation && generation.id != next }).unwrap();
        assert_eq!(closed_second.close_reason, Some(CloseReason::Budget));
        assert_eq!(state.generations[&next].close_reason, None);
        assert_eq!(state.generations[&next].base_commit, state.candidates[second].commit);
        assert_eq!(state.frontier, None);
        assert!(lab.archive(&opened.generation).join("code").exists());
        assert_eq!(git::head(&lab.work()).unwrap(), state.candidates[second].commit);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loop_revises_then_keeps_within_its_run_limit() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "broken-then-fixed", 30);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(2), 0, None).unwrap();
        assert_eq!(run.generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 2));
        assert_eq!(run.closed, None);
        assert_eq!(run.results.len(), 2);
        assert_eq!(run.results[0]["verdict"], "revise");
        assert_eq!(run.results[1]["verdict"], "keep");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        let first = run.results[0]["candidate"].as_str().unwrap();
        let second = run.results[1]["candidate"].as_str().unwrap();
        assert_eq!(state.candidates[second].revises.as_deref(), Some(first));
        assert_eq!(state.candidates[second].parent.as_deref(), Some(first));
        assert_eq!(state.frontier.as_deref(), Some(second));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_promote_lands_the_keep_on_the_subject() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(1), 0, Some(&subject)).unwrap();
        assert_eq!(run.results[0]["verdict"], "keep");
        let candidate = run.results[0]["candidate"].as_str().unwrap().to_string();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Closed, 1));
        assert_eq!(run.closed, Some(CloseReason::Promoted));
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert!(state.current_generation.is_none());
        assert_eq!(state.generations[&opened.generation].close_reason, Some(CloseReason::Promoted));
        assert_eq!(state.candidates[&candidate].status, CandidateStatus::Keep);
        assert_eq!(state.frontier.as_deref(), Some(candidate.as_str()));
        assert_eq!(git::head(&subject).unwrap(), state.candidates[&candidate].commit);
        assert_ne!(git::head(&subject).unwrap(), base);
        let events = harness_core::log::load(&lab.events()).unwrap();
        assert!(events.iter().all(|event| !matches!(event.body, EventBody::PromoteBlocked(_))));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_promote_blocked_by_a_moved_subject_keeps_the_loop_running() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();
        fs::write(subject.join("result.json"), improved(90.0)).unwrap();
        let advanced = git::commit_all(&subject, "advance outside the loop").unwrap().unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(1), 0, Some(&subject)).unwrap();
        assert_eq!(run.results[0]["verdict"], "keep");
        let candidate = run.results[0]["candidate"].as_str().unwrap().to_string();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 1));
        assert_eq!(run.closed, None);
        assert_eq!(git::head(&subject).unwrap(), advanced);
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!(state.candidates[&candidate].status, CandidateStatus::Keep);
        let events = harness_core::log::load(&lab.events()).unwrap();
        let blocked: Vec<_> = events.iter().filter_map(|event| match &event.body {
            EventBody::PromoteBlocked(payload) => Some((event.generation.clone(), payload)), _ => None }).collect();
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].0.as_deref(), Some(opened.generation.as_str()));
        assert_eq!(blocked[0].1.id, candidate);
        assert!(blocked[0].1.reason.contains("must sit on it or ahead of it"), "{}", blocked[0].1.reason);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn without_auto_promote_the_keep_stays_parked() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        let opened = init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(1), 0, None).unwrap();
        assert_eq!(run.results[0]["verdict"], "keep");
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 1));
        assert_eq!(run.closed, None);
        assert_eq!(git::head(&subject).unwrap(), base);
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        let events = harness_core::log::load(&lab.events()).unwrap();
        assert!(events.iter().all(|event| !matches!(event.body, EventBody::PromoteBlocked(_))));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loop_keeps_proposing_past_the_refusals_and_stops_at_the_run_limit() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        write_proposer_spec(&spec_path, &base, "fail", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(3), 0, None).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 3));
        assert_eq!(run.results.len(), 3);
        assert!(run.results.iter().all(|result| result.get("refusal").is_some()));
        assert!(Lab::new(&lab).state().unwrap().candidates.is_empty());

        let run = loop_propose(&spec_path, &lab, &task, Some(2), 0, None).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 2));
        assert_eq!(run.results.len(), 2);
        assert!(run.results.iter().all(|result| result.get("refusal").is_some()));
        let lab = Lab::new(&lab);
        assert!(lab.state().unwrap().candidates.is_empty());
        assert!(git::is_clean(&lab.work()).unwrap());
        assert_eq!(git::head(&lab.work()).unwrap(), base);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loop_appends_refusal_feedback_to_the_lab_task_once_per_cause() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        write_proposer_spec(&spec_path, &base, "fail", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(4), 0, None).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 4));
        assert_eq!(run.results.len(), 4);
        assert!(run.results.iter().all(|result| result.get("refusal").is_some()));

        let lab_task = Lab::new(&lab).root().join("task.md");
        let written = fs::read_to_string(&lab_task).unwrap();
        assert_eq!(written.matches("## 拒否フィードバック(自動)").count(), 1);
        assert!(written.contains("この理由で3回拒否された: 「worker exited with code 3」"), "{written}");
        assert!(written.contains("以降の提案はこの指摘に必ず従うこと。"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loop_fails_at_once_on_a_dirty_work_tree() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();
        fs::write(Lab::new(&lab).work().join("stray.txt"), "dirty").unwrap();

        let error = loop_propose(&spec_path, &lab, &task, None, 0, None).unwrap_err().to_string();
        assert!(error.contains("uncommitted changes"), "{error}");
        assert!(Lab::new(&lab).state().unwrap().candidates.is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loop_fails_when_the_task_file_disappears_between_runs() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        let task = root.join("task.md");
        let mut spec = spec_json(&base, 10);
        spec["proposer"] = serde_json::json!({
            "command": ["cmd", "/D", "/Q", "/C", "stub.cmd"],
            "timeoutSec": 30,
            "env": {
                "PROPOSER_MODE": "delete-task",
                "PROPOSER_PROMPT_COPY": spec_path
                    .with_file_name("prompt-copy.txt")
                    .display()
                    .to_string(),
                "TASK_PATH": task.display().to_string(),
            }
        });
        write_spec_json(&spec_path, spec);
        init(&spec_path, &lab, &subject, None).unwrap();
        fs::write(&task, "Make it fast.\n").unwrap();

        let error = loop_propose(&spec_path, &lab, &task, Some(2), 0, None).unwrap_err().to_string();
        assert!(error.contains(task.display().to_string().as_str()), "{error}");
        assert_eq!(Lab::new(&lab).state().unwrap().candidates.len(), 1);

        fs::remove_dir_all(root).unwrap();
    }

    fn subject_with_reviewer(root: &Path) -> String {
        subject_repo(root);
        fs::write(
            root.join("reviewer.cmd"),
            concat!(
                "@echo off\r\n",
                "findstr \"^\" > \"%PROPOSER_PROMPT_COPY%\"\r\n",
                "if \"%REVIEWER_MODE%\" == \"refuse\" (\r\n",
                "  echo {\"verdict\":\"refuse\",\"cause\":\"requirements\",\"reason\":\"misses the task\"}\r\n",
                ") else if \"%REVIEWER_MODE%\" == \"refuse2\" (\r\n",
                "  echo {\"verdict\":\"refuse\",\"cause\":\"maintainability\",\"reason\":\"tangles the flow\"}\r\n",
                ") else if \"%REVIEWER_MODE%\" == \"garbage\" (\r\n",
                "  echo not json\r\n",
                ") else if \"%REVIEWER_MODE%\" == \"dirty\" (\r\n",
                "  echo x > stray.txt\r\n",
                "  echo {\"verdict\":\"accept\"}\r\n",
                ") else (\r\n",
                "  echo {\"verdict\":\"accept\"}\r\n",
                ")\r\n",
                "exit /b 0\r\n"
            ),
        )
        .unwrap();
        git::run(root, &["add", "reviewer.cmd"]).unwrap();
        git::run(root, &["commit", "--quiet", "--amend", "--no-edit"]).unwrap();
        git::head(root).unwrap()
    }

    fn write_review_gate(spec_path: &Path, lab: &Path, mode: &str, command: Option<&str>) {
        fs::write(
            Lab::new(lab).review_gate(),
            serde_json::json!({
                "command": ["cmd", "/D", "/Q", "/C", command.unwrap_or("reviewer.cmd")],
                "timeoutSec": 30,
                "env": {
                    "REVIEWER_MODE": mode,
                    "PROPOSER_PROMPT_COPY": spec_path
                        .with_file_name("prompt-copy.txt")
                        .display()
                        .to_string(),
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    fn lab_for_review_gate() -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf, String) {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_with_reviewer(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        (root, lab, spec_path, base)
    }

    #[test]
    fn the_review_gate_refuses_a_keep_and_records_the_refusal() {
        let (root, lab, spec_path, _) = lab_for_review_gate();
        write_review_gate(&spec_path, &lab, "refuse", None);

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "review refused: requirements (misses the task)");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.candidates.len(), 1);
        let candidate = state.candidates.values().next().unwrap();
        assert_eq!(candidate.status, CandidateStatus::RejectReview);
        let events = fs::read_to_string(lab.events()).unwrap();
        assert!(events.contains("proposal_refused"), "{events}");
        assert!(events.contains("reject_review"), "{events}");
        assert_eq!(git::head(&lab.work()).unwrap(), candidate.commit);
        assert!(git::is_clean(&lab.work()).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_review_gate_accepts_a_keep() {
        let (root, lab, spec_path, _) = lab_for_review_gate();
        write_review_gate(&spec_path, &lab, "accept", None);

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        assert_eq!(proposal.reason, None);
        let prompt = fs::read_to_string(root.join("prompt-copy.txt")).unwrap().replace("\r\n", "\n");
        assert!(prompt.contains("# Review candidate"), "{prompt}");
        assert!(prompt.contains("## Review rubric"), "{prompt}");
        assert!(prompt.contains("LAB_RESULT_FILE"), "{prompt}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.candidates[&proposal.candidate].status, CandidateStatus::Keep);
        assert!(git::is_clean(&lab.work()).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_reviewer_refuses_with_the_review_failed_cause() {
        let (root, lab, spec_path, _) = lab_for_review_gate();
        write_review_gate(&spec_path, &lab, "accept", Some("missing-reviewer.cmd"));

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.starts_with("review refused: review-failed (reviewer exited with code"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.candidates.len(), 1);
        assert!(state.candidates.values().all(|candidate| candidate.status == CandidateStatus::RejectReview));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn without_a_marker_the_gate_stays_off() {
        let (root, lab, spec_path, _) = lab_for_review_gate();

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let prompt = fs::read_to_string(root.join("prompt-copy.txt")).unwrap().replace("\r\n", "\n");
        assert!(prompt.starts_with("# Candidate "), "{prompt}");
        assert!(prompt.contains("# Review candidate") == false, "{prompt}");
        let lab = Lab::new(&lab);
        assert!(!lab.worker(&proposal.candidate).join("review-stdout.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn three_same_cause_review_refusals_escalate_to_a_keep_with_notes() {
        let (root, lab, spec_path, _) = lab_for_review_gate();
        write_review_gate(&spec_path, &lab, "refuse", None);

        assert!(propose(&spec_path, &lab, None).is_err());
        assert!(propose(&spec_path, &lab, None).is_err());
        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        assert_eq!(proposal.reason.as_deref(), Some("review refused: requirements (misses the task)"));
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let noted: Vec<_> = state.candidates.values().filter(|record| record.review_notes.is_some()).collect();
        assert_eq!(noted.len(), 1);
        assert_eq!(noted[0].status, CandidateStatus::Keep);
        assert_eq!(noted[0].review_notes.as_deref(), Some("review refused: requirements (misses the task)"));
        let events = fs::read_to_string(lab.events()).unwrap();
        assert_eq!(events.matches("proposal_refused").count(), 2);
        assert!(events.contains("review_notes"), "{events}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn different_causes_do_not_escalate() {
        let (root, lab, spec_path, _) = lab_for_review_gate();
        write_review_gate(&spec_path, &lab, "refuse", None);
        assert!(propose(&spec_path, &lab, None).is_err());
        write_review_gate(&spec_path, &lab, "refuse2", None);
        assert!(propose(&spec_path, &lab, None).is_err());
        write_review_gate(&spec_path, &lab, "refuse", None);

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "review refused: requirements (misses the task)");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.candidates.len(), 3);
        assert!(state.candidates.values().all(|record| record.review_notes.is_none()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_escalated_keep_does_not_auto_promote() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_with_reviewer(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        write_review_gate(&spec_path, &lab, "refuse", None);
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(3), 0, Some(&subject)).unwrap();
        assert_eq!(run.results.len(), 3);
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(git::head(&subject).unwrap(), base);
        let events = harness_core::log::load(&lab.events()).unwrap();
        let blocked: Vec<_> = events.iter()
            .filter_map(|event| match &event.body { EventBody::PromoteBlocked(blocked) => Some(blocked), _ => None })
            .collect();
        assert_eq!(blocked.len(), 1);
        assert!(blocked[0].reason.starts_with("review notes require a manual promote"), "{}", blocked[0].reason);
        let noted: Vec<_> = state.candidates.values().filter(|record| record.review_notes.is_some()).collect();
        assert_eq!(noted.len(), 1);
        assert_eq!(noted[0].status, CandidateStatus::Keep);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_feedback_reaches_task_md_once_per_cause() {
        let (root, lab, spec_path, _) = lab_for_review_gate();
        write_review_gate(&spec_path, &lab, "refuse", None);

        assert!(propose(&spec_path, &lab, None).is_err());
        assert!(propose(&spec_path, &lab, None).is_err());
        let notes = fs::read_to_string(Lab::new(&lab).root().join("task.md")).unwrap();
        assert_eq!(notes.matches("レビューフィードバック").count(), 1);
        assert!(notes.contains("review refused: requirements (misses the task)"), "{notes}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_concluded_candidate_between_review_refusals_resets_the_streak() {
        let (root, lab, spec_path, base) = lab_for_review_gate();
        write_proposer_spec(&spec_path, &base, "improve-twice", 30);
        write_review_gate(&spec_path, &lab, "refuse", None);
        assert!(propose(&spec_path, &lab, None).is_err());
        assert!(propose(&spec_path, &lab, None).is_err());
        write_review_gate(&spec_path, &lab, "accept", None);
        assert!(propose(&spec_path, &lab, None).is_ok());
        write_review_gate(&spec_path, &lab, "refuse", None);

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "review refused: requirements (misses the task)");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.candidates.len(), 4);
        assert!(state.candidates.values().all(|record| record.review_notes.is_none()));
        fs::remove_dir_all(root).unwrap();
    }

    fn correction_files(root: &Path) -> (String, String) {
        let request = root.join("correct-request.txt");
        let grounds = root.join("correct-grounds.txt");
        fs::write(&request, "raise the reps\n").unwrap();
        fs::write(&grounds, "reps 5 was too noisy\n").unwrap();
        (
            fs::read_to_string(&request).unwrap(),
            fs::read_to_string(&grounds).unwrap(),
        )
    }

    #[test]
    fn correct_rebranches_from_the_frontier_keep_and_carries_the_budget() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab_path = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab_path, &subject, None).unwrap();
        let lab = Lab::new(&lab_path);
        let task = lab.root().join("task.md");
        fs::write(&task, "original contract\nline two\n").unwrap();
        let mut state = lab.state().unwrap();
        let first = state.current_generation.clone().unwrap();
        lab.append(
            &mut state,
            Event::with_generation(
                Some(first.clone()),
                EventBody::BudgetSpent(BudgetSpent { seconds: 10.0 }),
            )
            .unwrap(),
        )
        .unwrap();

        let proposal = propose(&spec_path, &lab_path, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let (request, grounds) = correction_files(&root);
        let corrected = correct(&spec_path, &lab_path, &request, &grounds).unwrap();

        let state = lab.state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(corrected.generation.as_str()));
        assert_eq!(state.generations.len(), 2);
        let previous = &state.generations[&first];
        assert_eq!(previous.status, GenerationStatus::Closed);
        assert_eq!(previous.close_reason, Some(CloseReason::Human));
        let opened = &state.generations[corrected.generation.as_str()];
        assert_ne!(opened.spec_hash, previous.spec_hash);
        assert_eq!(opened.base_commit, proposal.commit);
        assert_eq!(state.frontier, None);
        assert_eq!(corrected.keep.as_deref(), Some(proposal.candidate.as_str()));
        assert_eq!(git::head(&lab.work()).unwrap(), proposal.commit);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert_eq!(opened.budget.max_iterations, 9);
        assert_eq!(opened.budget.revision_cap, 2);
        assert_eq!(opened.budget.max_tokens, 1000);
        assert!(opened.budget.max_seconds < 60, "{}", opened.budget.max_seconds);

        let (spec, spec_hash) = Spec::load(&lab.spec()).unwrap();
        assert_eq!(spec_hash, opened.spec_hash);
        assert!(spec.acceptance.is_some());
        assert_eq!(
            hash::hash_parts(&[("gate", &serde_json::to_vec(&spec.gate).unwrap())]),
            opened.gate_hash
        );
        assert_eq!(
            hash::hash_parts(&[("oracle", &serde_json::to_vec(&spec.oracle).unwrap())]),
            opened.oracle_hash
        );

        let events = harness_core::log::load(&lab.events()).unwrap();
        let recorded = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::InstructionCorrected(payload) => Some((event.generation.is_none(), payload)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].0);
        assert_eq!(recorded[0].1.request, "raise the reps\n");
        assert_eq!(recorded[0].1.grounds, "reps 5 was too noisy\n");

        let contract = fs::read_to_string(&task).unwrap();
        assert!(contract.starts_with("original contract\nline two\n"), "{contract}");
        assert!(contract.contains("## correct #1"), "{contract}");
        assert!(contract.contains("raise the reps"), "{contract}");
        assert!(contract.contains("reps 5 was too noisy"), "{contract}");

        let again = correct(&spec_path, &lab_path, "again", "why not").unwrap();
        let state = lab.state().unwrap();
        let third = &state.generations[again.generation.as_str()];
        assert_ne!(third.spec_hash, opened.spec_hash);
        assert_ne!(third.spec_hash, previous.spec_hash);
        assert_eq!(third.base_commit, base);
        assert_eq!(again.keep, None);
        assert_eq!(git::head(&lab.work()).unwrap(), base);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correct_carries_the_used_tokens_into_the_next_budget() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab_path = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab_path, &subject, None).unwrap();
        let lab = Lab::new(&lab_path);
        let mut state = lab.state().unwrap();
        let first = state.current_generation.clone().unwrap();
        for (tokens_in, tokens_out) in [(300u64, 200u64), (100u64, 0u64)] {
            lab.append(
                &mut state,
                Event::with_generation(
                    Some(first.clone()),
                    EventBody::WorkerUsage(harness_core::event::WorkerUsage {
                        tokens_in,
                        tokens_out,
                        context: 0,
                    }),
                )
                .unwrap(),
            )
            .unwrap();
        }

        let proposal = propose(&spec_path, &lab_path, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let corrected = correct(&spec_path, &lab_path, "tighten the budget", "tokens ran hot").unwrap();

        let state = lab.state().unwrap();
        let opened = &state.generations[corrected.generation.as_str()];
        assert_eq!(opened.budget.max_tokens, 400);

        let mut state = lab.state().unwrap();
        let current = state.current_generation.clone().unwrap();
        lab.append(
            &mut state,
            Event::with_generation(
                Some(current),
                EventBody::WorkerUsage(harness_core::event::WorkerUsage {
                    tokens_in: 500,
                    tokens_out: 500,
                    context: 0,
                }),
            )
            .unwrap(),
        )
        .unwrap();
        let again = correct(&spec_path, &lab_path, "again", "still hot").unwrap();
        let state = lab.state().unwrap();
        let third = &state.generations[again.generation.as_str()];
        assert_eq!(third.budget.max_tokens, 0);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correct_without_a_keep_restarts_from_the_base_commit() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();

        let corrected = correct(&spec_path, &lab, "redo it", "the draft was wrong").unwrap();
        assert_eq!(corrected.keep, None);
        assert_eq!(corrected.base, base);
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert_eq!(state.generations.len(), 2);
        let opened = &state.generations[corrected.generation.as_str()];
        assert_eq!(opened.base_commit, base);
        assert_eq!(opened.budget.max_iterations, 10);
        assert_eq!(git::head(&lab.work()).unwrap(), base);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correct_refuses_a_closed_lab() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject, None).unwrap();
        close_generation(&lab).unwrap();

        let error = correct(&spec_path, &lab, "late request", "late grounds").unwrap_err().to_string();
        assert!(error.contains("closed"), "{error}");
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.generations.len(), 1);
        assert!(state.current_generation.is_none());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correct_verifies_the_new_base_before_it_closes_the_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab_path = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab_path, &subject, None).unwrap();
        let lab = Lab::new(&lab_path);
        fs::write(
            lab.root().join("subject"),
            root.join("moved-away").display().to_string(),
        )
        .unwrap();

        let error = correct(&spec_path, &lab_path, "redo", "subject moved").unwrap_err().to_string();
        let state = lab.state().unwrap();
        assert!(state.current_generation.is_some(), "{error}");
        assert_eq!(state.generations.len(), 1);
        let events = harness_core::log::load(&lab.events()).unwrap();
        assert!(events.iter().all(|event| !matches!(event.body, EventBody::InstructionCorrected(_))));
        assert_eq!(fs::read_to_string(lab.root().join("task.md")).unwrap_or_default(), "");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correct_verifies_the_keep_source_before_it_closes_the_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab_path = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab_path, &subject, None).unwrap();
        let lab = Lab::new(&lab_path);
        let proposal = propose(&spec_path, &lab_path, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        fs::remove_dir_all(lab.work()).unwrap();

        let error = correct(&spec_path, &lab_path, "redo", "work tree vanished").unwrap_err().to_string();
        assert!(error.contains("no work tree"), "{error}");
        let state = lab.state().unwrap();
        assert!(state.current_generation.is_some(), "{error}");
        assert_eq!(state.generations.len(), 1);
        let events = harness_core::log::load(&lab.events()).unwrap();
        assert!(events.iter().all(|event| !matches!(event.body, EventBody::InstructionCorrected(_))));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correct_refuses_a_stale_archive_before_it_closes_the_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab_path = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab_path, &subject, None).unwrap();
        let lab = Lab::new(&lab_path);
        let previous = lab.state().unwrap().current_generation.clone().unwrap();
        let code = lab.archive(&previous).join("code");
        fs::create_dir_all(&code).unwrap();

        let error = correct(&spec_path, &lab_path, "redo", "stale archive").unwrap_err().to_string();
        assert!(error.contains("archived code"), "{error}");
        let state = lab.state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(previous.as_str()));
        assert_eq!(state.generations.len(), 1);
        let events = harness_core::log::load(&lab.events()).unwrap();
        assert!(events.iter().all(|event| !matches!(event.body, EventBody::InstructionCorrected(_))));
        assert_eq!(fs::read_to_string(lab.root().join("task.md")).unwrap_or_default(), "");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_keeps_a_tracked_final_report_intact() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        subject_repo(&subject);
        fs::write(subject.join("final-report.json"), "{\"schemaVersion\":1}").unwrap();
        git::run(&subject, &["add", "final-report.json"]).unwrap();
        git::run(&subject, &["commit", "--quiet", "-m", "track the report"]).unwrap();
        let base = git::head(&subject).unwrap();
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let work = Lab::new(&lab).work();
        assert!(work.join("final-report.json").exists());
        let listed = git::run(&work, &["show", "--name-only", "--format=", &proposal.commit]).unwrap();
        assert!(!listed.lines().any(|line| line.trim() == "final-report.json"), "{listed}");
        let restored = fs::read_to_string(work.join("final-report.json")).unwrap();
        assert_eq!(restored, "{\"schemaVersion\":1}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_and_revise_run_after_a_correction() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "broken-then-fixed", 30);
        init(&spec_path, &lab, &subject, None).unwrap();

        let refused = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(refused.verdict, Verdict::Revise);
        let work = Lab::new(&lab).work();
        fs::remove_file(work.join("broken")).unwrap();
        let revised_commit = git::commit_all(&work, "halve ms").unwrap().unwrap();
        let revised = revise(&spec_path, &lab, Some(&revised_commit), None).unwrap();
        assert_eq!(revised.verdict, Verdict::Keep);
        let corrected = correct(&spec_path, &lab, "restart", "the gate was unstable").unwrap();
        assert_eq!(corrected.keep.as_deref(), Some(revised.candidate.as_str()));

        let after = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(after.verdict, Verdict::Revise);
        let work = Lab::new(&lab).work();
        fs::remove_file(work.join("broken")).unwrap();
        let fixed_commit = git::commit_all(&work, "halve ms again").unwrap().unwrap();
        let fixed = revise(&spec_path, &lab, Some(&fixed_commit), None).unwrap();
        assert_eq!(fixed.verdict, Verdict::Keep);
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let second = state.candidates_of(&corrected.generation);
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].id, after.candidate);
        assert_eq!(second[1].revises.as_deref(), Some(after.candidate.as_str()));
        assert_eq!(second[1].parent.as_deref(), Some(after.candidate.as_str()));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_timeout_records_the_worker_final_report() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "final-report", 1);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker timed out after 1s"), "{error}");
        assert!(error.contains("probe spent"), "{error}");
        assert!(error.contains("probe unfinished"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let generation = state.generations.values().next().unwrap();
        assert_eq!(generation.refusals, 1);
        let refusal = generation.last_refusal.clone().unwrap();
        assert!(refusal.contains("probe spent"), "{refusal}");
        assert!(refusal.contains("probe unfinished"), "{refusal}");
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("final-report.json").exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_oversized_final_report_keeps_the_plain_timeout_refusal() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "oversized-report", 1);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker timed out after 1s"), "{error}");
        assert!(!error.contains("final report"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let generation = state.generations.values().next().unwrap();
        assert_eq!(generation.refusals, 1);
        let refusal = generation.last_refusal.clone().unwrap();
        assert!(refusal.contains("worker timed out after 1s"), "{refusal}");
        assert!(!refusal.contains("final report"), "{refusal}");
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_final_report_keeps_the_plain_timeout_refusal() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "bad-report", 1);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker timed out after 1s"), "{error}");
        assert!(!error.contains("final report"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let generation = state.generations.values().next().unwrap();
        assert_eq!(generation.refusals, 1);
        let refusal = generation.last_refusal.clone().unwrap();
        assert!(refusal.contains("worker timed out after 1s"), "{refusal}");
        assert!(!refusal.contains("final report"), "{refusal}");
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_empty_final_report_keeps_the_plain_timeout_refusal() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "empty-report", 1);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker timed out after 1s"), "{error}");
        assert!(!error.contains("final report"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let generation = state.generations.values().next().unwrap();
        assert_eq!(generation.refusals, 1);
        let refusal = generation.last_refusal.clone().unwrap();
        assert!(refusal.contains("worker timed out after 1s"), "{refusal}");
        assert!(!refusal.contains("final report"), "{refusal}");
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn capped_trims_and_clamps_the_report_fields() {
        assert_eq!(capped("  padded  "), "padded");
        assert_eq!(capped(&"g".repeat(200)), "g".repeat(200));
        let value = capped(&format!("{}tail-marker", "g".repeat(300)));
        assert_eq!(value.chars().count(), 200);
        assert!(!value.contains("tail-marker"));
    }

    #[test]
    fn a_giant_final_report_is_capped_in_the_refusal_reason() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "giant-report", 1);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker timed out after 1s"), "{error}");
        assert!(error.contains("final report"), "{error}");
        assert!(error.contains(&"g".repeat(200)), "{error}");
        assert!(!error.contains("tail-marker"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let generation = state.generations.values().next().unwrap();
        let refusal = generation.last_refusal.clone().unwrap();
        assert!(refusal.contains("final report"), "{refusal}");
        assert!(!refusal.contains("tail-marker"), "{refusal}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_final_report_with_an_empty_field_omits_it_from_the_refusal() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "half-report", 1);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker timed out after 1s"), "{error}");
        assert!(error.contains("; final report: unfinished probe unfinished"), "{error}");
        assert!(!error.contains("spent"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let generation = state.generations.values().next().unwrap();
        let refusal = generation.last_refusal.clone().unwrap();
        assert!(refusal.contains("; final report: unfinished probe unfinished"), "{refusal}");
        assert!(!refusal.contains("spent"), "{refusal}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_report_without_the_schema_version_is_still_recorded() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "lenient-report", 1);
        init(&spec_path, &lab, &subject, None).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert!(error.contains("worker timed out after 1s"), "{error}");
        assert!(error.contains("probe spent"), "{error}");
        assert!(error.contains("probe unfinished"), "{error}");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        let generation = state.generations.values().next().unwrap();
        assert_eq!(generation.refusals, 1);
        let refusal = generation.last_refusal.clone().unwrap();
        assert!(refusal.contains("; final report: spent probe spent"), "{refusal}");
        assert!(refusal.contains(" / unfinished probe unfinished"), "{refusal}");
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn propose_swallows_a_leftover_final_report() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "report-ok", 30);
        init(&spec_path, &lab, &subject, None).unwrap();
        let proposal = propose(&spec_path, &lab, None).unwrap();
        let lab = Lab::new(&lab);
        assert!(!lab.work().join("final-report.json").exists());
        let listed = git::run(&lab.work(), &["show", "--name-only", "--format=", &proposal.commit]).unwrap();
        assert!(!listed.lines().any(|line| line.trim() == "final-report.json"), "{listed}");
        let stored = git::run(&lab.work(), &["cat-file", "-e", &format!("{}:final-report.json", proposal.commit)]);
        assert!(stored.is_err(), "{stored:?}");
        fs::remove_dir_all(root).unwrap();
    }
}
