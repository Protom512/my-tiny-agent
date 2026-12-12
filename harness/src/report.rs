//! The status summary (harness-design.md 8.3 "status"): budget left, frontier, and the candidates
//! of the current generation in proposal order. Read-only over the state.
use std::path::Path;
use harness_core::state::{Candidate, FailedCheck, Generation, GenerationStatus, TransformClass};
use serde::Serialize;
use time::OffsetDateTime;
use crate::{lab::Lab, rules, spec::ObjectiveSpec, spec::Spec};
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report { /// The open generation, or the latest closed one once the lab stopped.
    pub generation: Option<GenerationReport>,
    /// Why the generation must close, when a stop rule fired (harness-design.md 7).
    pub stop_reason: Option<String>, /// The raw state, for anything the summary leaves out.
    pub state: harness_core::state::State, }
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationReport { pub id: String,     pub status: GenerationStatus,     pub class: TransformClass,
    pub base_commit: String,     pub close_reason: Option<String>,     pub refusals: u32,
    pub last_refusal: Option<String>, /// The candidate a new proposal should build on, with its commit.
    pub frontier: Option<CandidateReport>,     pub budget: BudgetReport, pub candidates: Vec<CandidateReport>,
    /// Candidates in `revise`: a gate failure with revisions left (harness-design.md 4).
    pub awaiting_revision: Vec<CandidateReport>,
    /// The improvement a keep needs over the baseline median, once a baseline exists.
    pub keep_needs: Option<KeepNeeds>, }
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepNeeds { pub improvement: f64,     pub baseline: f64,     pub min_effect: f64,     pub mad: f64, }
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetReport { pub iterations: BudgetLine,     pub seconds: BudgetLine,     pub revision_cap: u32,
    /// Zero until a proposer reports token use (harness-design.md 10, I2).
    pub tokens: BudgetLine, }
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetLine { pub counted: bool,     pub used: Option<u64>,     pub max: u64, }
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateReport { pub seq: u32,     pub id: String,     pub status: String,     pub commit: String,
    pub revises: Option<String>,     pub metrics: Vec<harness_core::result::Metric>,
    pub gate: Option<harness_core::result::GateResult>,     pub failed_checks: Vec<FailedCheck>, }
pub fn report(lab_root: &Path) -> harness_core::Result<Report> { let lab = Lab::new(lab_root);
    let state = lab.state()?;
    // The lab's own copy of the spec carries the target rule; without it the budget and stall
    // rules alone decide.
    let objective = Spec::load(&lab.spec()).ok().map(|(spec, _)| spec.objective);
    Ok(report_of_with(&state, objective.as_ref(), OffsetDateTime::now_utc())) }
pub fn report_of(state: &harness_core::state::State, now: OffsetDateTime) -> Report { report_of_with(state, None, now) }
fn report_of_with(     state: &harness_core::state::State,     objective: Option<&ObjectiveSpec>,
    now: OffsetDateTime, ) -> Report {
    let generation = state .current_generation .as_ref() .and_then(|id| state.generations.get(id))
        .or_else(|| state.generations.values().max_by_key(|generation| generation.opened_at.clone())) .cloned();
    let stop_reason = generation .as_ref() .filter(|generation| generation.status == GenerationStatus::Open)
        .and_then(|generation| rules::stop_reason(state, &generation.id, now, objective))
        .map(|reason| format!("{reason:?}"));
    let generation = generation.map(|generation| generation_report(state, &generation, objective, now));
    Report { generation, stop_reason, state: state.clone() } }
pub fn write_document(lab_root: &Path, summary: &Report) -> harness_core::Result<()> {
    if !lab_root.is_dir() { return Ok(()); }
    std::fs::write(lab_root.join("state.json"), serde_json::to_string_pretty(summary)?)?;
    Ok(()) }
pub fn write_state(lab_root: &Path) -> harness_core::Result<()> { write_document(lab_root, &report(lab_root)?) }
fn generation_report(     state: &harness_core::state::State,     generation: &Generation,
    objective: Option<&ObjectiveSpec>,     now: OffsetDateTime, ) -> GenerationReport {
    let candidates: Vec<Candidate> = state.candidates_of(&generation.id).into_iter().cloned().collect();
    let frontier = state .frontier .as_ref()
        .and_then(|id| candidates.iter().find(|candidate| &candidate.id == id)) .map(CandidateReport::from);
    // What still awaits a revision: the candidates `propose` and `revise` would continue from.
    // A candidate a later candidate revises is no longer waiting.
    let awaiting_revision = crate::operations::awaiting_revision(state, &generation.id) .into_iter()
        .map(CandidateReport::from) .collect();
    let budget = &generation.budget;
    let (iterations, seconds) = rules::budget_used(state, generation, now);
    let keep_needs = objective.and_then(|objective| {
        let epoch = generation.baseline_epochs.iter().max_by_key(|epoch| epoch.epoch)?;
        let median = epoch.metrics.iter().find(|metric| metric.name == objective.metric)?.value;
        let mad = *epoch.mad.get(&objective.metric)?;
        Some(KeepNeeds { improvement: harness_core::judge::keep_threshold(median, mad, objective.min_effect),
            baseline: median, min_effect: objective.min_effect, mad }) });
    GenerationReport { id: generation.id.clone(),         status: generation.status,         class: generation.class,
        base_commit: generation.base_commit.clone(),
        close_reason: generation.close_reason.map(crate::worker::word),         refusals: generation.refusals,
        last_refusal: generation.last_refusal.clone(),         frontier,         budget: BudgetReport {
            iterations: BudgetLine { counted: true, used: Some(iterations as u64), max: budget.max_iterations as u64 },
            seconds: BudgetLine { counted: true, used: Some(seconds), max: budget.max_seconds },
            revision_cap: budget.revision_cap,
            tokens: BudgetLine { counted: false, used: None, max: budget.max_tokens },         },
        candidates: candidates.iter().map(CandidateReport::from).collect(),         awaiting_revision, keep_needs,     } }
impl From<&Candidate> for CandidateReport { fn from(candidate: &Candidate) -> Self { Self {
            seq: candidate.seq,             id: candidate.id.clone(), status: format!("{:?}", candidate.status),
            commit: candidate.commit.clone(),             revises: candidate.revises.clone(),
            metrics: candidate.metrics.clone(),             gate: candidate.gate.clone(),
            failed_checks: candidate.failed_checks.clone(),         } } }
#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::state::{Budget, CandidateStatus, CloseReason, Scope, State};

    fn generation(status: GenerationStatus, max_iterations: u32) -> Generation {
        Generation {
            id: "g1".into(),
            status,
            class: TransformClass::Tune,
            spec_hash: "s".into(),
            oracle_hash: "o".into(),
            gate_hash: "g".into(),
            base_commit: "base".into(),
            baseline_epochs: vec![],
            budget: Budget { max_iterations, ..Budget::default() },
            scope: Scope::default(),
            close_reason: None,
            closed_at: None,
            refusals: 0,
            last_refusal: None,
            spent_seconds: 0.0,
            opened_at: OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap(),
        }
    }

    fn candidate(seq: u32, status: CandidateStatus) -> Candidate {
        Candidate {
            id: format!("c{seq}"),
            generation: "g1".into(),
            commit: format!("commit-{seq}"),
            parent: None,
            revises: (seq == 3).then(|| "c2".into()),
            status,
            metrics: vec![],
            gate: None,
            baseline_epoch: Some(0),
            seq,
            failed_checks: Vec::new(),
        }
    }

    #[test]
    fn summary_counts_the_budget_and_names_what_awaits_a_revision() {
        let mut state = State::default();
        state.generations.insert("g1".into(), generation(GenerationStatus::Open, 5));
        state.current_generation = Some("g1".into());
        for (seq, status) in [
            (1, CandidateStatus::Keep),
            (2, CandidateStatus::Revise),
            (3, CandidateStatus::RejectGate),
            (4, CandidateStatus::Revise),
        ] {
            let candidate = candidate(seq, status);
            state.candidates.insert(candidate.id.clone(), candidate);
        }
        state.frontier = Some("c1".into());

        let report = report_of(&state, OffsetDateTime::now_utc());
        assert_eq!(report.stop_reason, None);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["generation"]["budget"]["seconds"]["max"], 3600);
        assert_eq!(json["generation"]["budget"]["tokens"], serde_json::json!({
            "counted": false, "used": null, "max": 1000000,
        }));
        assert_eq!(json["generation"]["budget"]["iterations"], serde_json::json!({
            "counted": true, "used": 4, "max": 5,
        }));
        assert_eq!(json["state"]["frontier"], "c1");
        let generation = report.generation.unwrap();
        assert_eq!((generation.budget.iterations.used, generation.budget.iterations.max), (Some(4), 5));
        assert_eq!(generation.frontier.unwrap().commit, "commit-1");
        assert_eq!(generation.candidates.len(), 4);
        let awaiting: Vec<String> = generation.awaiting_revision.iter().map(|c| c.id.clone()).collect();
        // c2 was revised by c3 and no longer waits; c4 waits unrevised. The candidates list
        // still shows both, the status of each unchanged.
        assert_eq!(awaiting, ["c4"]);

        // An exhausted budget is reported, and a closed lab shows its last generation.
        state.generations.get_mut("g1").unwrap().budget.max_iterations = 4;
        assert_eq!(report_of(&state, OffsetDateTime::now_utc()).stop_reason, Some("Budget".into()));
        state.generations.get_mut("g1").unwrap().status = GenerationStatus::Closed;
        state.generations.get_mut("g1").unwrap().close_reason = Some(CloseReason::Stalled);
        state.current_generation = None;
        let report = report_of(&state, OffsetDateTime::now_utc());
        assert_eq!(report.stop_reason, None);
        assert_eq!(report.generation.unwrap().close_reason, Some("stalled".into()));

        // No generation at all is an empty summary, not an error.
        assert!(report_of(&State::default(), OffsetDateTime::now_utc()).generation.is_none());
    }
}
