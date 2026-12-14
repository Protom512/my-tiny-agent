//! Lab operations: open a generation, measure a baseline, evaluate a candidate, promote a keeper.
use std::path::{Path, PathBuf};
use std::collections::BTreeMap;
use harness_core::event::{ BaselineMeasured, BudgetSpent, CandidateMeasured, CandidateProposed, CandidateVerdict, Event, EventBody,
    GenerationClosed, GenerationOpened, ProposalRefused, };
use harness_core::blob::BlobStore;
use harness_core::hash;
use harness_core::judge::{self, BaselineStats, Judgment};
use harness_core::result::{GateStatus, Metric};
use harness_core::state::{ Candidate, CandidateStatus, CloseReason, FailedCheck, Generation, GenerationStatus,
    State, TransformClass, Verdict, };
use harness_core::{Error, Result};
use uuid::Uuid;
use crate::git;
use crate::lab::Lab;
use crate::measure::{self, BaselineMeasurement, BaselineOutcome, Evidence, Outcome};
use crate::rules;
use crate::spec::{Network, ObjectiveSpec, Spec};
use time::OffsetDateTime;
use std::cell::RefCell;
thread_local! {
    static NARRATION: RefCell<Vec<String>> = RefCell::new(Vec::new());
}
pub(crate) fn narrate(line: String) { NARRATION.with(|buffer| buffer.borrow_mut().push(line)); }
pub(crate) fn flush_narration() {
    NARRATION.with(|buffer| {
        for line in buffer.borrow().iter() { eprintln!("{line}"); }
        buffer.borrow_mut().clear();
    });
}
#[derive(Debug)]
pub struct Opened { pub generation: String,     pub base: String, }
/// Clone the subject at the spec's base commit, open a generation, and measure epoch zero.
/// A lab whose generations are all closed opens its next generation here (harness-design.md 8.3 再開).
pub fn init(spec_path: &Path, lab_root: &Path, subject: &Path) -> Result<Opened> {
    let (spec, spec_hash) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    verify_commit(subject, &spec.generation.base_commit)?;
    std::fs::create_dir_all(lab.root())?;
    let mut state = lab.state()?;
    if let Some(open) = state.current_generation.clone() { return Err(Error::State(format!(
            "generation {open} is still open; promote or close it before opening a new one" ))); }
    // Code left behind by a generation closed before archiving existed belongs to the latest one.
    if lab.work().exists() {
        let latest = state .generations .values() .max_by_key(|generation| generation.opened_at.clone())
            .ok_or_else(|| {
                Error::Runner(format!("{} belongs to no generation; remove it first", lab.work().display())) })?;
        archive(&lab, &latest.id)?; }
    if spec_path != lab.spec() { std::fs::copy(spec_path, lab.spec())?; }
    git::clone_at(subject, &lab.work(), &spec.generation.base_commit)?;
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
    lab.append(         &mut state,         Event::with_generation(             Some(generation.clone()),
        EventBody::GenerationOpened(GenerationOpened {
            id: generation.clone(),                 class: spec.generation.class, spec_hash,
            oracle_hash: hash::hash_parts(&[("oracle", &serde_json::to_vec(&spec.oracle)?)]),
            gate_hash: hash::hash_parts(&[("gate", &serde_json::to_vec(&spec.gate)?)]),
            base_commit: spec.generation.base_commit.clone(),
            budget: spec.generation.budget.clone(),                 scope: spec.generation.scope.clone(),
        }),         )?,     )?;
    if let Some((measured, spent)) = zero {
        charge(&lab, &mut state, spent)?;
        lab.append(         &mut state,         Event::with_generation(             Some(generation.clone()),
            EventBody::BaselineMeasured(BaselineMeasured { epoch: 0,                 reps: spec.objective.reps,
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
/// Re-measure the baseline at a new epoch. Old verdicts keep their original epoch.
pub fn baseline(spec_path: &Path, lab_root: &Path) -> Result<u32> { let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let epoch = generation.baseline_epochs.iter().map(|e| e.epoch).max().map_or(0, |e| e + 1);
    measure_baseline(&spec, &lab, &mut state, epoch)?;
    close_when_budget_spent(spec_path, lab_root)?;
    Ok(epoch) }
fn measure_baseline(spec: &Spec, lab: &Lab, state: &mut State, epoch: u32) -> Result<()> { require_clean_work(lab)?;
    let blobs = lab.blobs();
    let started = std::time::Instant::now();
    let outcome = measure::baseline(spec, &lab.work(), &blobs)?;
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
    /// Set when a stop rule closed the generation with this verdict (harness-design.md 7).
    pub closed: Option<CloseReason>, }
/// Measure the given commit, or the current work HEAD when omitted, and record the verdict.
pub fn evaluate(spec_path: &Path, lab_root: &Path, commit: Option<&str>) -> Result<Evaluation> {
    let (spec, _) = Spec::load(spec_path)?;
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.clone();
    let link = Link { parent: state.frontier.clone(), revises: None, base: generation.base_commit.clone() };
    run_candidate(&spec, &lab, &mut state, commit, link, None, true, true) }
/// harness-design.md 8.3 "revision を提案": a new candidate whose parent and `revises` are the
/// candidate waiting in `revise`. Without `revises`, exactly one candidate must await a revision
/// (in `revise` and not revised yet).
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
    run_candidate(&spec, &lab, &mut state, commit, link, None, true, true) }
/// What `harness propose` records and prints: the candidate plus its commit and prompt.
#[derive(Debug)]
pub struct Proposal {
    pub candidate: String,     pub commit: String,     pub verdict: Verdict,     pub reason: Option<String>,
    pub closed: Option<CloseReason>,     pub prompt: PathBuf, }
/// Why `propose` stopped. Its refusals are reported as `harness: <message>`: the whole message,
/// with no category between (the command's contract). Any other failure keeps the report of the
/// error it wraps, as the other commands print it.
#[derive(Debug, thiserror::Error)]
pub enum ProposeError { /// The spec's proposer block is missing or broken, or the worker failed, timed out, left
    /// nothing or edited out of scope: nothing is recorded, the work tree is clean at the parent.
    #[error("{0}")]
    Refused(String),
    #[error("the generation was closed ({0:?})")]
    Closed(CloseReason), /// A failure the other commands meet as well: preconditions, git, io, the measurement.
    #[error(transparent)]
    Other(#[from] Error), }
impl From<std::io::Error> for ProposeError { fn from(error: std::io::Error) -> Self { Self::Other(error.into()) } }
/// harness-design.md 8.3 "candidate を提案" and 8.6: run the spec's proposer in the work tree
/// and record its edits as a candidate, measured like `evaluate --commit <sha>`. A worker that
/// fails, times out, leaves nothing or edits out of scope records nothing; the work tree is
/// left clean at the parent.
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
fn propose_once(spec_path: &Path, lab_root: &Path, task: Option<&Path>) -> std::result::Result<Proposal, ProposeError> {
    let (spec, _) = Spec::load(spec_path)?;
    // The block is validated first, before anything else. Its refusals are the spec's own:
    // `Spec::proposer` fails only through `Error::Schema`, and they name no category.
    let proposer = spec.proposer().map_err(|error| match error {
        Error::Schema(message) => ProposeError::Refused(message),         other => ProposeError::Other(other), })?;
    // The file is read again for every run (harness-design.md 8.3): when it has
    // disappeared by then, that run fails with a message that names the path.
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
    // The parent: the candidate awaiting a revision, else the frontier, else the base.
    let link = proposal_link(&state, &generation)?;
    let work = lab.work();
    git::run(&work, &["checkout", "--quiet", "--detach", &link.base])?;
    // The repository as it is before the worker runs (harness-design.md 8.6).
    let snapshot = git::snapshot_repo(&work)?;
    // The id exists before the worker runs: its directory carries it, and the prompt names it.
    let candidate = format!("cand-{}", Uuid::new_v4().simple());
    let worker = lab.worker(&candidate);
    std::fs::create_dir_all(&worker)?;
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
        failed_checks: failed,         started: &rfc3339(worker_started),         limit: &rfc3339(worker_limit),     });
    let prompt_path = worker.join("prompt.md");
    std::fs::write(&prompt_path, &prompt)?;
    let worker_at = std::time::Instant::now();
    let run = crate::worker::run(proposer, &work, &prompt)?;
    charge(&lab, &mut state, worker_at.elapsed().as_secs_f64())?;
    // Everything between the worker's exit and the recording of the candidate cleans up after
    // itself (harness-design.md 8.6): repository files first, then the edits.
    let parent = link.base.clone();
    let proposed = (|| -> std::result::Result<Proposal, ProposeError> {
        std::fs::write(worker.join("stdout.txt"), &run.stdout)?;
        std::fs::write(worker.join("stderr.txt"), &run.stderr)?;
        if let Some(message) =
            refusal(&run, proposer.timeout_sec, &work, &parent, &snapshot, &generation.scope.universe)?
        { return Err(ProposeError::Refused(message)); }
        let subject = crate::worker::commit_subject(&run.stdout, &candidate);
        let commit = git::commit_all_as(&work, &subject)?
            .ok_or_else(|| ProposeError::Refused("worker left no changes".into()))?;
        // Step 8: exactly like `evaluate --commit <sha>`, under the id the worker was given.
        // The stop rules do not run here: they applied before the worker, and apply again only
        // after the recording and the measurement — a candidate whose worker finished is never
        // lost to the clock.
        let evaluation = run_candidate(&spec, &lab, &mut state, Some(&commit), link, Some(candidate.clone()), false, true)?;
        Ok(Proposal { candidate: evaluation.candidate,             commit,             verdict: evaluation.verdict,
            reason: evaluation.reason,             closed: evaluation.closed,             prompt: prompt_path, }) })();
    match proposed { Ok(proposal) => Ok(proposal),         Err(error) => {
            // State on disk is the truth about the recording: a recorded candidate keeps its
            // commit and its place at the frontier; anything else leaves the repository files
            // and the work tree as they were at the parent.
            let recorded = lab.state().is_ok_and(|state| state.candidates.contains_key(&candidate));
            if !recorded { clean_up_after_worker(&work, &parent, &snapshot); }
            Err(error) } } }
/// The JSON object `harness propose` prints for one run; the loop echoes it in `results`.
pub fn proposal_json(proposal: &Proposal) -> serde_json::Value { serde_json::json!({ "candidate": proposal.candidate,
        "commit": proposal.commit, "verdict": proposal.verdict, "reason": proposal.reason, "closed": proposal.closed,
        "prompt": proposal.prompt, }) }
/// One run of the unattended loop, as the `loop` command reports it.
#[derive(Debug)]
pub struct LoopRun { /// The generation the loop watched, when the lab opened one at all.
    pub generation: Option<String>,     pub stopped: rules::LoopStop,     pub runs: usize,
    /// One entry per proposal, in order: the JSON object `propose` prints, or `{"refusal": …}`.
    pub results: Vec<serde_json::Value>, /// The generation's close reason, from the state after the last run.
    pub closed: Option<CloseReason>, }
pub fn loop_propose(spec_path: &Path, lab_root: &Path, task: &Path, run_limit: Option<usize>, wait_sec: u64) -> Result<LoopRun> {
    if !task.exists() { return Err(Error::Runner(format!("task file {} does not exist", task.display()))); }
    let lab = Lab::new(lab_root);
    let mut watch = lab.state().ok().and_then(|state| state.current_generation.clone())
        .map(|generation| crate::interrupt::Watch::spawn(lab.events(), generation));
    let mut runs = 0;
    let mut results = Vec::new();
    let mut stopped = None;
    let mut closed = None;
    let mut generation_id = None;
    while stopped.is_none() { let mut state = lab.state()?;
        let watched = loop_generation(&state).map(|generation| (generation.id.clone(), generation.close_reason));
        generation_id = watched.as_ref().map(|(id, _)| id.clone());
        if state.current_generation.is_none() {
            if succeeds_from_keep(&state) {
                watch = None;
                let next = open_next_generation(spec_path, &lab, &mut state)?;
                generation_id = Some(next.clone());
                watch = Some(crate::interrupt::Watch::spawn(lab.events(), next));
                continue; }
            closed = watched.as_ref().and_then(|(_, reason)| *reason);
            stopped = Some(rules::LoopStop::Closed);
            break; }
        match resume(spec_path, lab_root) { Ok(Some(proposal)) => { results.push(proposal_json(&proposal));
                runs += 1;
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
                runs += 1; }
            Err(ProposeError::Refused(message)) => { results.push(serde_json::json!({ "refusal": message }));
                runs += 1;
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
        let evaluation = run_candidate(&spec, &lab, &mut state, Some(&commit), link, Some(target.id.clone()), false, false)?;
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
        let verdict_at = std::time::Instant::now();
        lab.append(&mut state, Event::with_generation(Some(generation.id.clone()),
            EventBody::CandidateVerdict(CandidateVerdict { id: target.id.clone(), verdict }))?)?;
        narrate(format!("candidate_verdict {} {verdict:?}", target.id));
        charge(&lab, &mut state, verdict_at.elapsed().as_secs_f64())?;
        let closed = close_if_stopped(&lab, &mut state, &spec.objective)?;
        return Ok(Some(Proposal { candidate: target.id.clone(), commit, verdict, reason: None, closed, prompt })); }
    Ok(None) }
/// The generation the loop watches: the open one, else the latest closed one.
fn loop_generation(state: &State) -> Option<&Generation> {
    state .current_generation .as_ref() .and_then(|id| state.generations.get(id))
        .or_else(|| state.generations.values().max_by_key(|generation| generation.opened_at.clone())) }
/// Undo a run that records nothing: the repository files go back first — the worker's own
/// exclude rule must not hide its files from the discard — then the edits go. Errors are
/// printed: the operator needs the original failure, not the cleanup's.
fn clean_up_after_worker(work: &Path, parent: &str, snapshot: &git::RepoSnapshot) {
    if let Err(error) = git::restore_repo(work, snapshot) { eprintln!("harness: {error}"); }
    if let Err(error) = git::discard_changes(work, parent) { eprintln!("harness: {error}"); } }
/// Why the worker's run records nothing (harness-design.md 8.6): it timed out, failed, moved
/// HEAD, edited the repository's configuration, left nothing, or edited outside the universe.
/// `None` when its edits may be committed.
fn refusal(run: &crate::worker::WorkerRun, timeout_sec: u64, work: &Path, base: &str, snapshot: &git::RepoSnapshot, universe: &[String]) -> Result<Option<String>> {
    if run.timed_out { return Ok(Some(format!("worker timed out after {timeout_sec}s"))); }
    if let Some(seconds) = run.silent { return Ok(Some(format!("worker was silent for {seconds}s"))); }
    if run.exit_code != Some(0) { let code = run.exit_code.map_or("unknown".to_string(), |code| code.to_string());
        let last_words = String::from_utf8_lossy(&run.stderr)
            .lines().rev().map(str::trim).find(|line| !line.is_empty())
            .map(|line| line.chars().take(200).collect::<String>());
        return Ok(Some(match last_words {
            Some(line) => format!("worker exited with code {code}: {line}"),
            None => format!("worker exited with code {code}"),
        })); }
    // HEAD is where `propose` left it, and the repository's configuration — `.git/config`, the
    // exclude rule, the hooks — is what it was before the worker ran.
    if git::head(work)?.as_str() != base { return Ok(Some("worker moved HEAD".into())); }
    if git::snapshot_repo(work)? != *snapshot { return Ok(Some("worker edited the repository's configuration".into()));
    }
    let changes = git::changes(work)?;
    if changes.is_empty() { return Ok(Some("worker left no changes".into())); }
    let outside = crate::worker::out_of_scope(&changes, universe);
    Ok((!outside.is_empty()).then(|| format!("worker edited out of scope: {}", outside.join(", ")))) }
/// Where a candidate hangs in the DAG (harness-design.md 4) and the commit it must descend from:
/// the generation's base, or the revised candidate's commit.
struct Link { parent: Option<String>,     revises: Option<String>,     base: String, }
/// The candidates of `generation` waiting in `revise` that nothing revises yet: what `propose`
/// and `revise` continue from, and what `harness status` still awaits a revision.
pub(crate) fn awaiting_revision<'a>(state: &'a State, generation: &str) -> Vec<&'a Candidate> {
    state .candidates_of(generation) .into_iter() .filter(|candidate| { candidate.status == CandidateStatus::Revise
                && !state .candidates .values() .any(|other| other.revises.as_deref() == Some(candidate.id.as_str()))
        }) .collect() }
/// The one candidate a revision or a proposal continues from, when exactly one awaits; two or
/// more are ambiguous.
fn only_pending<'a>(pending: &[&'a Candidate]) -> Result<Option<&'a Candidate>> { match pending {
        [only] => Ok(Some(only)),         [] => Ok(None),         many => {
            Err(Error::Runner(format!("{} candidates await a revision; name one with --revises", many.len()))) } } }
/// Where a proposal hangs (harness-design.md 8.3 "candidate を提案"): as the revision of the
/// candidate awaiting one, else on the frontier, else on the generation's base.
fn proposal_link(state: &State, generation: &Generation) -> Result<Link> {
    if let Some(only) = only_pending(&awaiting_revision(state, &generation.id))? { return Ok(Link {
            parent: Some(only.id.clone()),             revises: Some(only.id.clone()),
            base: only.commit.clone(),         }); }
    let frontier = state.frontier.as_deref().and_then(|id| state.candidates.get(id));
    Ok(match frontier { Some(frontier) if frontier.generation == generation.id => {
            Link { parent: Some(frontier.id.clone()), revises: None, base: frontier.commit.clone() } }
        _ => Link { parent: None, revises: None, base: generation.base_commit.clone() },     }) }
/// What every candidate needs first (harness-design.md 7): the stop rules, which may close the
/// generation, then a baseline the verdict can be judged against. `apply_stop_rules` is false
/// for `propose`'s candidate: the rules ran before the worker, and run again only after the
/// candidate is recorded and measured — a candidate whose worker finished is never lost to the
/// clock.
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
/// `named` is the id already given to a worker (`propose`); None picks a fresh one.
fn run_candidate(     spec: &Spec,     lab: &Lab,     state: &mut State,     commit: Option<&str>,
    link: Link,     named: Option<String>,     apply_stop_rules: bool,     records_proposal: bool,
) -> Result<Evaluation> {
    let generation = open_generation(state)?.clone();
    let (generation, epoch, baseline) = prelude(lab, state, &generation, spec, apply_stop_rules)?;
    require_clean_work(lab)?;
    if let Some(commit) = commit { verify_commit(&lab.work(), commit)?;
        git::run(&lab.work(), &["checkout", "--quiet", "--detach", commit])?; }
    let commit = git::head(&lab.work())?;
    // harness-design.md 8.3: a candidate is made from its parent.
    if !git::is_ancestor(&lab.work(), &link.base, &commit)? {
        return Err(Error::Runner(format!("candidate {commit} is not a descendant of {}", link.base))); }
    let candidate = named.unwrap_or_else(|| format!("cand-{}", Uuid::new_v4().simple()));
    if records_proposal {
        lab.append(         state,         Event::with_generation(             Some(generation.id.clone()),
            EventBody::CandidateProposed(CandidateProposed {
                id: candidate.clone(),                 commit: commit.clone(),
                parent: link.parent,                 revises: link.revises,             }),         )?, )?;
        narrate(format!("candidate_proposed {candidate}")); }
    let measured_at = std::time::Instant::now();
    let outcome = measure::measure(spec, &lab.work(), &lab.blobs())?;
    let measured_seconds = measured_at.elapsed().as_secs_f64();
    let judgment = Judgment { reps: spec.objective.reps,         min_effect: spec.objective.min_effect,
        max_relative_spread: spec.objective.max_relative_spread, target: spec.objective.target };
    let (verdict, reason, _) = match outcome { Outcome::Measured(measured) => {
            let value = objective_value(&measured.result.metrics, &spec.objective.metric)?;
            let verdict = judge::decide(                 baseline,                 value,
                spec.objective.direction,                 &measured.result.gate,                 judgment,             );
            // harness-design.md 4: a gate failure is revised until the cap, then it is final.
            let verdict = match verdict { Verdict::RejectGate
                    if state.revision_depth(&candidate) < generation.budget.revision_cap as usize => { Verdict::Revise }
                other => other,             };
            let failed_checks = parse_failed_checks(&lab.blobs(), &measured.evidence);
            charge(lab, state, measured_seconds)?;
            lab.append(                 state,                 Event::with_generation(
                    Some(generation.id.clone()), EventBody::CandidateMeasured(CandidateMeasured {
                        id: candidate.clone(), metrics: measured.result.metrics.clone(),
                        gate: measured.result.gate.clone(),                         baseline_epoch: epoch,
                        failed_checks: failed_checks.clone(),                     }),                 )?,             )?;
            narrate(format!("candidate_measured {candidate}"));
            (verdict, None, failed_checks) }
        Outcome::Crash { reason, .. } => { charge(lab, state, measured_seconds)?; (Verdict::Crash, Some(reason), Vec::new()) }
        Outcome::Invalid { reason, .. } => { charge(lab, state, measured_seconds)?; (Verdict::Invalid, Some(reason), Vec::new()) }     };
    let verdict_at = std::time::Instant::now();
    lab.append(         state,         Event::with_generation(             Some(generation.id.clone()),
            EventBody::CandidateVerdict(CandidateVerdict { id: candidate.clone(), verdict }),         )?, )?;
    narrate(format!("candidate_verdict {candidate} {verdict:?}"));
    charge(lab, state, verdict_at.elapsed().as_secs_f64())?;
    let closed = close_if_stopped(lab, state, &spec.objective)?;
    Ok(Evaluation { candidate, verdict, reason, closed }) }
/// Promote the current frontier. Tune is automatic; optimize needs an explicit approval.
pub fn promote(spec_path: &Path, lab_root: &Path, subject: &Path, approve_optimize: bool) -> Result<String> {
    let (spec, _) = Spec::load(spec_path)?;
    if spec.oracle.network == Network::Open { return Err(Error::Runner(
            "open generations do not promote; run the oracle offline or enforced (harness-design.md 8.4)"
                .into(),         )); }
    let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let mut keeps: Vec<(String, u32, String)> = state.candidates.values()
        .filter(|candidate| candidate.status == CandidateStatus::Keep)
        .filter_map(|candidate| state.generations.get(&candidate.generation)
            .map(|generation| (generation.opened_at.clone(), candidate.seq, candidate.id.clone())))
        .collect();
    keeps.sort();
    let (.., id) = keeps.pop().ok_or_else(|| Error::Runner("there is no keep candidate to promote".into()))?;
    let candidate = state.candidates.get(&id)
        .ok_or_else(|| Error::State(format!("unknown candidate {id}")))?.clone();
    let generation = state.generations.get(&candidate.generation)
        .ok_or_else(|| Error::State(format!("unknown generation {}", candidate.generation)))?.clone();
    let was_open = generation.status == GenerationStatus::Open;
    let code = if was_open { lab.work() } else { lab.archive(&generation.id).join("code") };
    match generation.class { TransformClass::Tune => {}
        TransformClass::Optimize if approve_optimize => {}
        TransformClass::Optimize => { return Err(Error::Runner("optimize promotion needs human approval".into())); }
        TransformClass::Explore => { return Err(Error::Runner("explore candidates are memo-only".into())); } }
    if !git::is_clean(subject)? { return Err(Error::Runner("subject has uncommitted changes".into())); }
    let head = git::head(subject)?;
    let ancestor = git::is_ancestor(&code, &head, &candidate.commit).unwrap_or(false);
    if !ancestor { return Err(Error::Runner(format!(
            "subject is at {head}; the keep {} must sit on it or ahead of it", candidate.commit ))); }
    if !code.exists() { return Err(Error::Runner(format!(
            "{} holds no code to re-measure; the generation cannot promote", code.display() ))); }
    // Re-measure the whole composition before touching the subject.
    if was_open { require_clean_work(&lab)?; }
    else if !git::is_clean(&code)? {
        return Err(Error::Runner("the archived code has uncommitted changes".into())); }
    let promotion_at = std::time::Instant::now();
    eprintln!("promote: measuring the keep {} again", candidate.id);
    let outcome = measure::measure(&spec, &code, &lab.blobs())?;
    if was_open { charge(&lab, &mut state, promotion_at.elapsed().as_secs_f64())?; }
    match outcome { Outcome::Measured(measured) => { if measured.result.gate.status != GateStatus::Pass {
                return Err(Error::Runner("promotion gate failed; candidate returned to the lab".into())); }
            let (_, baseline) = baseline_stats(&generation, &spec)?;
            let value = objective_value(&measured.result.metrics, &spec.objective.metric)?;
            let verdict = judge::decide(                 baseline,                 value,
                spec.objective.direction,                 &measured.result.gate,                 Judgment {
                    reps: spec.objective.reps,                     min_effect: spec.objective.min_effect,
                    max_relative_spread: spec.objective.max_relative_spread,
                    target: spec.objective.target,                 },             );
            if verdict != Verdict::Keep { return Err(Error::Runner(
                    "candidate no longer clears the objective; promotion stopped".into(), )); } }
        Outcome::Crash { reason, .. } => {
            return Err(Error::Runner(format!("promotion measurement crashed: {reason}"))); }
        Outcome::Invalid { reason, .. } => {
            return Err(Error::Runner(format!("promotion measurement invalid: {reason}"))); } }
    eprintln!("promote: landing the keep {} on the subject", candidate.id);
    git::fetch_from(subject, &code, &candidate.commit)?;
    git::run(subject, &["merge", "--quiet", "--ff-only", "FETCH_HEAD"])?;
    let promoted = git::head(subject)?;
    if was_open && state.frontier.as_deref() == Some(candidate.id.as_str()) {
        close(&lab, &mut state, &generation.id, CloseReason::Promoted)?; }
    Ok(promoted) }
/// Whether the lab's newest keep has reached the subject's HEAD: what `harness status --subject`
/// reports as `landed`.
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
/// A human ends the open generation (harness-design.md 3, 人間の判断).
pub struct Closed { pub generation: String,     pub reason: CloseReason,     pub archive: PathBuf, }
pub fn close_generation(lab_root: &Path) -> Result<Closed> { let lab = Lab::new(lab_root);
    let mut state = lab.state()?;
    let generation = open_generation(&state)?.id.clone();
    let archive = close(&lab, &mut state, &generation, CloseReason::Human)?;
    Ok(Closed { generation, reason: CloseReason::Human, archive }) }
/// Apply the stop rules (harness-design.md 7, 8.3 "close"). Some(reason) once the generation closed.
fn close_if_stopped(lab: &Lab, state: &mut State, objective: &ObjectiveSpec) -> Result<Option<CloseReason>> {
    let generation = open_generation(state)?.id.clone();
    match rules::stop_reason(state, &generation, OffsetDateTime::now_utc(), Some(objective)) {
        Some(reason) => {
            close(lab, state, &generation, reason)?;
            Ok(Some(reason)) }
        None => Ok(None),     } }
/// Record the reason, then keep the generation's code and spec under lab/archive/<gen>/ (9.3).
fn close(lab: &Lab, state: &mut State, generation: &str, reason: CloseReason) -> Result<PathBuf> {
    lab.append(         state,         Event::with_generation(             Some(generation.to_string()),
            EventBody::GenerationClosed(GenerationClosed { reason }),         )?,     )?;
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
                Err(error) => return Err(error.into()) } } }
    if lab.spec().exists() { std::fs::copy(lab.spec(), archive.join("spec.json"))?; }
    Ok(archive) }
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
    /// The stub worker of `propose`: reads its prompt, copies a copy of stdin to
    /// `%PROPOSER_PROMPT_COPY%`, then does what `%PROPOSER_MODE%` says. The modes that leave
    /// processes behind exit before `findstr`, so the prompt stays unread.
    const STUB_CMD: &str = concat!(
        "@echo off\r\n",
        "if \"%PROPOSER_MODE%\" == \"hold-stdin\" (\r\n",
        // A grandchild that inherited the worker's stdin but sent stdout and stderr to nul
        // keeps the prompt pipe open: the readers finish, the job stays alive.
        "  start /B \"\" cmd /D /Q /C \"ping -n 60 127.0.0.1 > nul\" >nul 2>&1\r\n",
        "  echo halve ms\r\n",
        "  exit /b 0\r\n",
        ")\r\n",
        "if \"%PROPOSER_MODE%\" == \"stray\" (\r\n",
        // A grandchild that closed all three pipes writes into the tree after the worker
        // exited: the change list must wait until the job is empty.
        "  start /B \"\" cmd /D /Q /C \"ping -n 3 127.0.0.1 > nul & echo late > stray.txt & ping -n 60 127.0.0.1 > nul\" <nul >nul 2>&1\r\n",
        "  echo halve ms\r\n",
        "  exit /b 0\r\n",
        ")\r\n",
        "findstr \"^\" > \"%PROPOSER_PROMPT_COPY%\"\r\n",
        "if \"%PROPOSER_MODE%\" == \"fail\" exit /b 3\r\n",
        "if \"%PROPOSER_MODE%\" == \"none\" exit /b 0\r\n",
        "if \"%PROPOSER_MODE%\" == \"sleep\" ping -n 30 127.0.0.1 >nul\r\n",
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
        // A valid line: the HEAD check must still pass so the configuration check is the one
        // that fires.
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
        // A run that records its candidate and takes the task file away with it: the loop's
        // next run must read the file again and fail, naming the path.
        "if \"%PROPOSER_MODE%\" == \"delete-task\" del \"%TASK_PATH%\"\r\n",
        "if \"%PROPOSER_MODE%\" == \"delete-task\" copy /Y improved.json result.json >nul\r\n",
        // A first edit that breaks the gate at the improved value, a second that repairs it.
        "if \"%PROPOSER_MODE%\" == \"broken-then-fixed\" (\r\n",
        "  copy /Y improved.json result.json >nul\r\n",
        "  findstr /C:\"## Earlier candidates\" \"%PROPOSER_PROMPT_COPY%\" >nul\r\n",
        "  if errorlevel 1 ( echo x > broken ) else ( del broken )\r\n",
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

    /// A spec whose proposer runs the stub worker in `mode`, with `timeout_sec` for the job.
    fn write_proposer_spec(path: &Path, base: &str, mode: &str, timeout_sec: u64) {
        write_proposer_spec_with_seconds(path, base, mode, timeout_sec, 60);
    }

    /// The same, with the generation's clock set to `max_seconds`.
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
                // `broken` is the gate's marker file (see GATE_CMD): a candidate may create
                // or remove it, but the worker's focus stays on result.json.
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

        let opened = init(&spec_path, &lab, &subject).unwrap();
        assert_eq!(opened.base, base);
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!(state.generations[&opened.generation].baseline_epochs.len(), 0);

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
        assert_eq!(evaluation.closed, None);

        let promoted = promote(&spec_path, &lab, &subject, false).unwrap();
        assert_eq!(promoted, candidate);
        assert_eq!(git::head(&subject).unwrap(), candidate);
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        // harness-design.md 9.3: the closed generation keeps its code in the archive, and the lab
        // opens the next generation on the promoted subject. Code left in place by an older
        // binary is archived on the way.
        let archived = Lab::new(&lab).archive(&opened.generation).join("code");
        assert!(archived.join(".git").exists());
        assert!(!Lab::new(&lab).work().exists());

        fs::write(subject.join("result.json"), improved(40.0)).unwrap();
        let advanced = git::commit_all(&subject, "advance outside the loop").unwrap().unwrap();
        write_spec(&spec_path, &advanced);
        fs::rename(&archived, Lab::new(&lab).work()).unwrap();
        let reopened = init(&spec_path, &lab, &subject).unwrap();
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
        let opened = init(&spec_path, &lab, &subject).unwrap();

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
    fn a_closed_generation_without_a_keep_refuses() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();
        let evaluation = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(evaluation.verdict, Verdict::RejectMetric);
        close_generation(&lab).unwrap();

        let error = promote(&spec_path, &lab, &subject, false).unwrap_err().to_string();
        assert!(error.contains("keep"), "{error}");
        assert_eq!(git::head(&subject).unwrap(), base);
        fs::remove_dir_all(root).unwrap();
    }

    /// The iteration budget closes the generation as soon as the last allowed candidate has a
    /// verdict; the code is archived and nothing more is measured (harness-design.md 7, 8.3).
    #[test]
    fn stop_rules_and_human_close_archive_the_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec_with_iterations(&spec_path, &base, 2);
        let opened = init(&spec_path, &lab, &subject).unwrap();

        // The base itself, measured twice: no improvement either time.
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

        // A human ends a generation too.
        let reopened = init(&spec_path, &lab, &subject).unwrap();
        let closed = close_generation(&lab).unwrap();
        assert_eq!((closed.generation, closed.reason), (reopened.generation, CloseReason::Human));
        assert!(closed.archive.join("code").exists());

        fs::remove_dir_all(root).unwrap();
    }

    fn improved(ms: f64) -> String {
        format!(r#"{{"schemaVersion":1,"metrics":[{{"name":"ms","value":{ms},"direction":"lower"}}]}}"#)
    }

    /// An improved metric with a failing gate is `revise` (harness-design.md 4): the original plus
    /// `revisionCap` revisions are tried, then the failure is final as reject(gate).
    #[test]
    fn gate_failure_is_revised_until_the_cap() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        fs::write(work.join("broken"), "").unwrap();
        git::commit_all(&work, "halve ms but break the gate").unwrap().unwrap();
        let original = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(original.verdict, Verdict::Revise);

        // A revision is built on the candidate it revises, not on the base.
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
        // The capped failure is final: nothing awaits a revision any more.
        let error = revise(&spec_path, &lab, None, None).unwrap_err().to_string();
        assert!(error.contains("no candidate awaits a revision"), "{error}");

        fs::remove_dir_all(root).unwrap();
    }

    /// A revision that repairs the gate is kept and becomes the frontier (harness-design.md 4).
    #[test]
    fn revision_that_repairs_the_gate_is_kept() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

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

    /// `propose` runs the stub worker, commits its edits as the harness and measures the
    /// candidate like `evaluate` (harness-design.md 8.3, 8.6). The prompt names the candidate
    /// and the parent it hangs from.
    #[test]
    fn propose_runs_the_worker_and_records_its_edits() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject).unwrap();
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
            "\nYou may edit only: result.json\nDo not run git; the harness commits for you.\n\n## Task\nMake it fast.\n"
        )), "{prompt}");
        // The worker got the same text on stdin, and the caller's environment plus the block.
        let received = fs::read_to_string(root.join("prompt-copy.txt")).unwrap();
        assert_eq!(received.replace("\r\n", "\n"), prompt);

        // The next proposal hangs from the frontier and sees the first one in its prompt.
        write_proposer_spec(&spec_path, &base, "regress", 30);
        let second = propose(&spec_path, lab.root(), None).unwrap();
        assert_eq!(second.verdict, Verdict::RejectMetric);
        let prompt = fs::read_to_string(&second.prompt).unwrap();
        assert!(
            prompt.ends_with(&format!("\n## Earlier candidates\n- 1 {} keep ms=50.0\n", proposal.candidate)),
            "{prompt}"
        );
        let state = lab.state().unwrap();
        assert_eq!(state.candidates[&second.candidate].parent.as_deref(), Some(proposal.candidate.as_str()));

        fs::remove_dir_all(root).unwrap();
    }

    /// A worker that fails, times out, leaves nothing or edits out of scope records nothing,
    /// and the work tree is clean at the parent again (harness-design.md 8.6).
    #[test]
    fn propose_refuses_and_leaves_the_tree_at_the_parent() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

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
            // The worker's output is kept for the operator even when nothing is recorded.
            assert_eq!(fs::read_dir(lab.root().join("worker")).unwrap().count(), index + 1, "{mode}");
        }

        fs::remove_dir_all(root).unwrap();
    }

    /// `propose` answers the stub worker in `mode` with exactly `message`: `main` prints
    /// `harness: {error}`, so nothing may stand between the prefix and the message. Nothing is
    /// recorded and the work tree is clean at the base again (harness-design.md 8.6).
    fn assert_refused(mode: &str, timeout_sec: u64, message: &str) {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, mode, timeout_sec);
        init(&spec_path, &lab, &subject).unwrap();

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

    /// Step 6 lists what differs from HEAD and what is untracked: a worker that stages its
    /// edits with `git add -A` still has changes, and a file it staged outside the scope is
    /// named (harness-design.md 9.5).
    #[test]
    fn propose_lists_staged_changes_and_names_a_staged_out_of_scope_file() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "stage", 30);
        init(&spec_path, &lab, &subject).unwrap();

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let lab = Lab::new(&lab);
        assert_eq!(git::head(&lab.work()).unwrap(), proposal.commit);
        assert!(git::is_clean(&lab.work()).unwrap());
        let frontier = proposal.commit;

        // The same edit, but staged together with a file outside the scope.
        write_proposer_spec(&spec_path, &base, "stage-outside", 30);
        let error = propose(&spec_path, lab.root(), None).unwrap_err().to_string();
        assert_eq!(error, "worker edited out of scope: notes.txt");
        let lab = Lab::new(lab.root());
        assert_eq!(git::head(&lab.work()).unwrap(), frontier);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("notes.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    /// A worker that commits on its own has moved HEAD: its run is refused and undone, the
    /// work tree back at the parent commit (harness-design.md 8.6).
    #[test]
    fn propose_refuses_a_worker_that_moved_head() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "move-head", 30);
        init(&spec_path, &lab, &subject).unwrap();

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

    /// A worker that edits the repository's configuration — `.git/config`, the exclude rule
    /// or a hook — is refused, and the files go back before the edits are discarded
    /// (harness-design.md 8.6).
    #[test]
    fn propose_refuses_a_worker_that_edits_the_repository_and_restores_it() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "repo-config", 30);
        init(&spec_path, &lab, &subject).unwrap();

        let before = git::snapshot_repo(&Lab::new(&lab).work()).unwrap();
        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "worker edited the repository's configuration");
        let lab = Lab::new(&lab);
        let state = lab.state().unwrap();
        assert!(state.candidates.is_empty());
        // The repository is what it was before the worker ran.
        assert_eq!(git::snapshot_repo(&lab.work()).unwrap(), before);
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    /// The discard removes what a real worker leaves behind: a nested repository it added,
    /// and the files its own `.gitignore` hides — the second clean pass sees the tree without
    /// the rule (harness-design.md 8.6).
    #[test]
    fn propose_discards_nested_repositories_and_ignored_files() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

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

    /// A grandchild that inherited the worker's stdin but redirected stdout and stderr keeps
    /// the prompt pipe open: the job is terminated, the writer does not wait for it, and the
    /// run returns in time (harness-design.md 10 I2).
    #[test]
    fn propose_reaps_a_grandchild_that_holds_stdin() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "hold-stdin", 30);
        init(&spec_path, &lab, &subject).unwrap();
        // A prompt larger than a pipe's 64 KiB buffer: the writer blocks until the job is gone.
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

    /// A grandchild that closed all three pipes goes on editing the tree: the change list
    /// waits until the job is empty, so its file is named and discarded (harness-design.md 10
    /// I2).
    #[test]
    fn propose_reaps_a_grandchild_that_keeps_editing_the_tree() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "stray", 30);
        init(&spec_path, &lab, &subject).unwrap();

        let error = propose(&spec_path, &lab, None).unwrap_err().to_string();
        assert_eq!(error, "worker edited out of scope: stray.txt");
        let lab = Lab::new(&lab);
        assert_eq!(git::head(&lab.work()).unwrap(), base);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("stray.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    /// The subject is plain text: the first stdout line that survives cleaning — ANSI escapes
    /// gone, control characters spaces, whitespace collapsed.
    #[test]
    fn propose_takes_a_plain_text_subject() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "ansi", 30);
        init(&spec_path, &lab, &subject).unwrap();

        let proposal = propose(&spec_path, &lab, None).unwrap();
        assert_eq!(proposal.verdict, Verdict::Keep);
        let lab = Lab::new(&lab);
        assert_eq!(git::run(&lab.work(), &["log", "-1", "--format=%s"]).unwrap(), "halve ms");
        fs::remove_dir_all(root).unwrap();
    }

    /// The clock cannot eat a finished candidate: when the budget runs out during the run,
    /// the candidate is still recorded and measured — and the spent budget closes the
    /// generation, keeper or not (harness-design.md 6).
    #[test]
    fn propose_records_the_candidate_when_the_budget_runs_out_during_the_run() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        // The generation expires while the stub worker sleeps for about two seconds.
        write_proposer_spec_with_seconds(&spec_path, &base, "slow", 30, 2);
        let opened = init(&spec_path, &lab, &subject).unwrap();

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

    /// A spec without a proposer block, or with a broken one, refuses `propose` before anything
    /// else with the message alone: no worker runs and nothing is recorded.
    #[test]
    fn propose_refuses_a_missing_or_broken_proposer_block_with_the_message_alone() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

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

    /// A proposal is the revision of the candidate awaiting one: it hangs from that candidate
    /// and its prompt carries the gate failures (harness-design.md 8.3 "revision を提案").
    #[test]
    fn propose_revises_the_candidate_awaiting_revision() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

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
        assert!(prompt.ends_with(&format!(
            "\n## Earlier candidates\n- 1 {} revise ms=50.0\n\n## Revision\nRevises: {}\nGate failures:\nbroken marker present\n",
            original.candidate, original.candidate
        )), "{prompt}");

        fs::remove_dir_all(root).unwrap();
    }

    /// Two candidates awaiting a revision are as ambiguous for a proposal as for `revise`.
    #[test]
    fn propose_refuses_when_two_candidates_await_revision() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_spec(&spec_path, &base);
        init(&spec_path, &lab, &subject).unwrap();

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

    /// The stub-worker spec with `objective.target` set.
    fn write_target_spec(path: &Path, base: &str, mode: &str, max_iterations: u32, target: f64) {
        let mut spec = spec_json(base, max_iterations);
        spec["objective"]["target"] = target.into();
        spec["proposer"] = serde_json::json!({
            "command": ["cmd", "/D", "/Q", "/C", "stub.cmd"],
            "timeoutSec": 30u64,
            "env": {
                "PROPOSER_MODE": mode,
                "PROPOSER_PROMPT_COPY": path.with_file_name("prompt-copy.txt").display().to_string(),
            }
        });
        write_spec_json(path, spec);
    }

    /// A baseline that already meets `objective.target` refuses `init` and leaves no open
    /// generation behind: the same lab opens again with a higher target (harness-design.md 7).
    #[test]
    fn init_refuses_a_baseline_that_meets_the_target() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        // The baseline measures 100.0: with `lower`, a target of 100.0 is already met.
        write_spec_json(&spec_path, {
            let mut spec = spec_json(&base, 10);
            spec["objective"]["target"] = 100.0.into();
            spec
        });
        let error = init(&spec_path, &lab, &subject).unwrap_err().to_string();
        assert!(error.contains("objective.target 100"), "{error}");

        // Nothing was opened, and the work tree the refused init cloned is gone.
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        assert!(state.generations.is_empty());
        assert!(!Lab::new(&lab).work().exists());

        // A target below the baseline opens the generation in the same lab directory.
        write_spec_json(&spec_path, {
            let mut spec = spec_json(&base, 10);
            spec["objective"]["target"] = 50.0.into();
            spec
        });
        let opened = init(&spec_path, &lab, &subject).unwrap();
        let state = Lab::new(&lab).state().unwrap();
        assert_eq!(state.current_generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!(state.generations.len(), 1);

        fs::remove_dir_all(root).unwrap();
    }

    /// The target rule runs where the other stop rules run: a kept candidate that reaches
    /// `objective.target` closes the generation as `target` — ahead of the budget — while a
    /// gate failure never triggers it, whatever its metric (harness-design.md 7).
    #[test]
    fn a_kept_candidate_at_the_target_closes_the_generation() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        // Two iterations in the budget; the target sits exactly at the improved value.
        write_spec_json(&spec_path, {
            let mut spec = spec_json(&base, 2);
            spec["objective"]["target"] = 50.0.into();
            spec
        });
        init(&spec_path, &lab, &subject).unwrap();

        // At the target but failing the gate: revise, and the generation stays open.
        let work = Lab::new(&lab).work();
        fs::write(work.join("result.json"), improved(50.0)).unwrap();
        fs::write(work.join("broken"), "").unwrap();
        git::commit_all(&work, "at the target but broken").unwrap().unwrap();
        let evaluated = evaluate(&spec_path, &lab, None).unwrap();
        assert_eq!(evaluated.verdict, Verdict::Revise);
        assert_eq!(evaluated.closed, None);
        assert!(Lab::new(&lab).state().unwrap().current_generation.is_some());

        // The gate repaired at the target: the keep closes the generation as `target`, not
        // `budget`, although the run also used up the last allowed iteration.
        fs::remove_file(work.join("broken")).unwrap();
        let repair = git::commit_all(&work, "repair the gate").unwrap().unwrap();
        let revised = revise(&spec_path, &lab, Some(&repair), None).unwrap();
        assert_eq!(revised.verdict, Verdict::Keep);
        assert_eq!(revised.closed, Some(CloseReason::Target));
        let state = Lab::new(&lab).state().unwrap();
        assert!(state.current_generation.is_none());
        // The failed candidate keeps its place in the log; the revision is the frontier.
        assert_eq!(state.candidates[&evaluated.candidate].status, CandidateStatus::Revise);
        assert_eq!(state.frontier.as_deref(), Some(revised.candidate.as_str()));

        fs::remove_dir_all(root).unwrap();
    }

    /// The loop stops for a generation closed before it started, without proposing.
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

        // A lab that was never initialised counts as closed, with no close reason.
        let fresh = root.join("fresh-lab");
        let run = loop_propose(&spec_path, &fresh, &task, None, 0).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Closed, 0));
        assert!(run.generation.is_none() && run.results.is_empty() && run.closed.is_none());

        let opened = init(&spec_path, &lab, &subject).unwrap();
        close_generation(&lab).unwrap();
        let run = loop_propose(&spec_path, &lab, &task, None, 0).unwrap();
        assert_eq!(run.generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Closed, 0));
        assert!(run.results.is_empty());
        assert_eq!(run.closed, Some(CloseReason::Human));

        // A task file that does not exist is a failure whose message names the path.
        let missing = root.join("no-such-task.md");
        let error = loop_propose(&spec_path, &lab, &missing, None, 0).unwrap_err().to_string();
        assert!(error.contains(missing.display().to_string().as_str()), "{error}");

        fs::remove_dir_all(root).unwrap();
    }

    /// One iteration in the budget: the generation closes as `budget` even with a keep,
    /// and the loop opens the next generation from that keep before it stops (harness-design.md 8.3).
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
        let opened = init(&spec_path, &lab, &subject).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(2), 0).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 2));
        assert_eq!(run.closed, None);
        assert_eq!(run.results.len(), 2);
        assert_eq!(run.results[0]["verdict"], "keep");
        assert_eq!(run.results[1]["verdict"], "keep", "{:?}", run.results[1]);
        let first = run.results[0]["candidate"].as_str().unwrap();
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

    /// A gate failure revises, and the loop's next run keeps the revision: the second
    /// candidate revises the first, and the run limit stops the loop while the generation
    /// stays open.
    #[test]
    fn loop_revises_then_keeps_within_its_run_limit() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "broken-then-fixed", 30);
        let opened = init(&spec_path, &lab, &subject).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(2), 0).unwrap();
        assert_eq!(run.generation.as_deref(), Some(opened.generation.as_str()));
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 2));
        assert_eq!(run.closed, None);
        assert_eq!(run.results.len(), 2);
        assert_eq!(run.results[0]["verdict"], "revise");
        assert_eq!(run.results[1]["verdict"], "keep");
        // The kept candidate revises the one before it, and the generation stays open.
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

    /// Proposals refused in a row no longer end the loop: it goes on until its run limit
    /// ends it, and nothing is recorded along the way.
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
        init(&spec_path, &lab, &subject).unwrap();

        let run = loop_propose(&spec_path, &lab, &task, Some(3), 0).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 3));
        assert_eq!(run.results.len(), 3);
        assert!(run.results.iter().all(|result| result.get("refusal").is_some()));
        assert!(Lab::new(&lab).state().unwrap().candidates.is_empty());

        let run = loop_propose(&spec_path, &lab, &task, Some(2), 0).unwrap();
        assert_eq!((run.stopped, run.runs), (rules::LoopStop::Runs, 2));
        assert_eq!(run.results.len(), 2);
        assert!(run.results.iter().all(|result| result.get("refusal").is_some()));
        let lab = Lab::new(&lab);
        assert!(lab.state().unwrap().candidates.is_empty());
        assert!(git::is_clean(&lab.work()).unwrap());
        assert_eq!(git::head(&lab.work()).unwrap(), base);

        fs::remove_dir_all(root).unwrap();
    }

    /// A dirty work tree is a failure of the first proposal: the loop ends at once with the
    /// error, before any candidate is recorded.
    #[test]
    fn loop_fails_at_once_on_a_dirty_work_tree() {
        let root = temp_dir();
        let subject = root.join("subject");
        let lab = root.join("lab");
        let base = subject_repo(&subject);
        let spec_path = root.join("spec.json");
        write_proposer_spec(&spec_path, &base, "improve", 30);
        init(&spec_path, &lab, &subject).unwrap();
        let task = root.join("task.md");
        fs::write(&task, "Make it fast.\n").unwrap();
        fs::write(Lab::new(&lab).work().join("stray.txt"), "dirty").unwrap();

        let error = loop_propose(&spec_path, &lab, &task, None, 0).unwrap_err().to_string();
        assert!(error.contains("uncommitted changes"), "{error}");
        assert!(Lab::new(&lab).state().unwrap().candidates.is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    /// The task file is read again for every run: when it has disappeared by the next run,
    /// that run fails with a message that names the path from the command line.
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
        init(&spec_path, &lab, &subject).unwrap();
        fs::write(&task, "Make it fast.\n").unwrap();

        // The first run keeps its candidate and takes the task file away with it; the second
        // run reads the file again and fails, and the message names the path.
        let error = loop_propose(&spec_path, &lab, &task, Some(2), 0).unwrap_err().to_string();
        assert!(error.contains(task.display().to_string().as_str()), "{error}");
        // The failure is recorded nowhere: the first candidate stays the only one.
        assert_eq!(Lab::new(&lab).state().unwrap().candidates.len(), 1);

        fs::remove_dir_all(root).unwrap();
    }
}
