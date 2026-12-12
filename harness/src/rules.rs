//! Stop rules of the operational planner (harness-design.md 7, 8.3 "close"), and the stop
//! decision of the unattended loop. Pure functions over state; nothing here runs a measurement.
use crate::spec::ObjectiveSpec;
use harness_core::result::Direction;
use harness_core::state::{CandidateStatus, CloseReason, Generation, State};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
/// "keep なし K = 5"
const NO_KEEP_LIMIT: usize = 5;
/// "同じ方向の gate 失敗 2 回"
const GATE_FAILURE_LIMIT: usize = 2;
/// Refused proposals in a row that end an unattended loop.
pub const REFUSAL_LIMIT: usize = 5;
/// Why an unattended loop stops. `Closed` also covers a lab that never opened a generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopStop { Closed,     Budget,     Runs,     Refusals, }
/// Iterations (proposed candidates) and seconds since the generation opened.
/// Tokens are not counted: the proposer that would report them does not exist yet.
pub fn budget_used(state: &State, generation: &Generation, now: OffsetDateTime) -> (usize, u64) {
    let iterations = state.candidates_of(&generation.id).len();
    let at = generation .closed_at .as_deref()
        .and_then(|closed| OffsetDateTime::parse(closed, &Rfc3339).ok()) .unwrap_or(now);
    let seconds = OffsetDateTime::parse(&generation.opened_at, &Rfc3339)
        .map(|opened| (at - opened).whole_seconds().max(0) as u64) .unwrap_or(0);
    (iterations, seconds) }
/// Why the generation must close, or None while it may continue. `objective` carries the
/// optional target rule; None keeps the budget and stall rules only.
pub fn stop_reason(     state: &State,     generation: &str,     now: OffsetDateTime,
    objective: Option<&ObjectiveSpec>, ) -> Option<CloseReason> {
    let generation = match state.generations.get(generation) {
        Some(generation) => generation,         None => return None,     };
    // The target comes first: a generation whose last allowed candidate reaches it closes
    // as target, not budget.
    if let Some(objective) = objective
        && target_reached(state, generation, objective)
    { return Some(CloseReason::Target); }
    let (iterations, seconds) = budget_used(state, generation, now);
    if iterations >= generation.budget.max_iterations as usize || seconds >= generation.budget.max_seconds {
        return Some(CloseReason::Budget); }
    // Only concluded verdicts count. A crash or an invalid measurement is not the candidate's
    // doing (harness-design.md 4), and a candidate in `revise` has not concluded yet.
    let mut concluded: Vec<CandidateStatus> = state .candidates_of(&generation.id) .into_iter()
        .map(|candidate| candidate.status) .filter(|status| { matches!(                 status,
                CandidateStatus::Keep | CandidateStatus::RejectMetric | CandidateStatus::RejectGate ) }) .collect();
    concluded.reverse();
    let latest = |limit: usize| concluded.iter().take(limit).copied().collect::<Vec<_>>();
    let tail = latest(NO_KEEP_LIMIT);
    if tail.len() == NO_KEEP_LIMIT && !tail.contains(&CandidateStatus::Keep) { return Some(CloseReason::Stalled); }
    let tail = latest(GATE_FAILURE_LIMIT);
    if tail.len() == GATE_FAILURE_LIMIT && tail.iter().all(|s| *s == CandidateStatus::RejectGate) {
        return Some(CloseReason::Stalled); }
    None }
/// The target rule: a kept candidate's value of the objective metric reaches `objective.target`.
/// A candidate that failed the gate never triggers it, whatever its metric: only a keep does.
pub fn target_reached(state: &State, generation: &Generation, objective: &ObjectiveSpec) -> bool {
    let Some(target) = objective.target else { return false; };
    state.candidates_of(&generation.id).into_iter().any(|candidate| { candidate.status == CandidateStatus::Keep
            && candidate .metrics .iter() .find(|metric| metric.name == objective.metric)
                .is_some_and(|metric| reaches(metric.value, target, objective.direction)) }) }
/// `value` meets `target` in the objective's direction.
pub fn reaches(value: f64, target: f64, direction: Direction) -> bool { match direction {
        Direction::Higher => value >= target,         Direction::Lower => value <= target,     } }
/// The unattended loop's decision: go on, or stop for the first reason that applies — the
/// generation closed (or never opened), the run limit was made, or five proposals in a row
/// were refused. Pure over the state read from disk.
pub fn loop_stop(     state: &State,     runs: usize,     consecutive_refusals: usize,
    run_limit: Option<usize>, ) -> Option<LoopStop> { if state.current_generation.is_none() {
        return Some(LoopStop::Closed); }
    let generation = state.current_generation.as_deref().and_then(|id| state.generations.get(id))?;
    let (iterations, seconds) = budget_used(state, generation, OffsetDateTime::now_utc());
    if iterations as u32 >= generation.budget.max_iterations || seconds >= generation.budget.max_seconds {
        return Some(LoopStop::Budget); }
    if run_limit.is_some_and(|limit| runs >= limit) { return Some(LoopStop::Runs); }
    if consecutive_refusals >= REFUSAL_LIMIT { return Some(LoopStop::Refusals); }
    None }
/// A kept candidate that still awaits its promotion sits at the frontier.
pub fn keep_awaits_promotion(state: &State, generation: &str) -> bool {
    state.frontier.as_deref().and_then(|id| state.candidates.get(id)).is_some_and(|candidate| {
        candidate.generation == generation && candidate.status == CandidateStatus::Keep }) }
#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::event::{
        BaselineMeasured, CandidateMeasured, CandidateProposed, CandidateVerdict, Event, EventBody,
        GenerationClosed, GenerationOpened,
    };
    use harness_core::fold;
    use harness_core::result::{Direction, GateResult, GateStatus, Metric};
    use harness_core::state::{Budget, ModelState, Scope, TransformClass, Verdict};
    use time::Duration;

    /// A generation with one measured candidate per verdict, concluded in the given order.
    fn generation_with(verdicts: &[Verdict], max_iterations: u32) -> State {
        let mut state = State::default();
        let mut budget = Budget::default();
        budget.max_iterations = max_iterations;
        fold::apply(
            &mut state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::GenerationOpened(GenerationOpened {
                    id: "g1".into(),
                    class: TransformClass::Tune,
                    spec_hash: "s".into(),
                    oracle_hash: "o".into(),
                    gate_hash: "g".into(),
                    base_commit: "abc".into(),
                    budget,
                    scope: Scope { universe: vec!["src".into()], current: vec![] },
                }),
            )
            .unwrap(),
        )
        .unwrap();
        fold::apply(
            &mut state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::BaselineMeasured(BaselineMeasured {
                    epoch: 0,
                    reps: 5,
                    metrics: vec![Metric {
                        name: "ms".into(),
                        value: 100.0,
                        unit: Some("ms".into()),
                        direction: Direction::Lower,
                    }],
                    mad: [("ms".to_string(), 1.0)].into(),
                    model_state: ModelState::Unloaded,
                }),
            )
            .unwrap(),
        )
        .unwrap();
        for (index, verdict) in verdicts.iter().enumerate() {
            let event = |body| Event::with_generation(Some("g1".into()), body).unwrap();
            // A conclusive gate failure is the end of its lineage: revised up to the cap, then
            // final. A crash or an invalid measurement is recorded without a measurement.
            let lineage = match verdict {
                Verdict::RejectGate => {
                    vec![(Verdict::Revise, true), (Verdict::Revise, true), (Verdict::RejectGate, true)]
                }
                Verdict::Crash | Verdict::Invalid => vec![(*verdict, false)],
                other => vec![(*other, true)],
            };
            let mut revises = None;
            for (step, (verdict, measured)) in lineage.into_iter().enumerate() {
                let id = if step == 0 { format!("c{index}") } else { format!("c{index}-r{step}") };
                fold::apply(
                    &mut state,
                    &event(EventBody::CandidateProposed(CandidateProposed {
                        id: id.clone(),
                        commit: format!("commit-{id}"),
                        parent: None,
                        revises: revises.clone(),
                    })),
                )
                .unwrap();
                if measured {
                    fold::apply(
                        &mut state,
                        &event(EventBody::CandidateMeasured(CandidateMeasured {
                            id: id.clone(),
                            metrics: vec![Metric {
                                name: "ms".into(),
                                value: 100.0,
                                unit: Some("ms".into()),
                                direction: Direction::Lower,
                            }],
                            gate: if matches!(verdict, Verdict::Revise | Verdict::RejectGate) {
                                GateResult { status: GateStatus::Fail, failures: vec!["broken".into()] }
                            } else {
                                GateResult { status: GateStatus::Pass, failures: vec![] }
                            },
                            baseline_epoch: 0,
                        })),
                    )
                    .unwrap();
                }
                fold::apply(
                    &mut state,
                    &event(EventBody::CandidateVerdict(CandidateVerdict { id: id.clone(), verdict })),
                )
                .unwrap();
                revises = Some(id);
            }
        }
        state
    }

    fn reason(verdicts: &[Verdict], max_iterations: u32) -> Option<CloseReason> {
        let state = generation_with(verdicts, max_iterations);
        stop_reason(&state, "g1", OffsetDateTime::now_utc(), None)
    }

    /// The test spec's objective: `ms`, lower is better, with the given target.
    fn objective(target: Option<f64>) -> ObjectiveSpec {
        serde_json::from_value(serde_json::json!({
            "metric": "ms",
            "direction": "lower",
            "reps": 5,
            "minEffect": 0.02,
            "maxRelativeSpread": 0.1,
            "target": target,
        }))
        .unwrap()
    }

    #[test]
    fn iterations_budget_closes_as_budget() {
        use Verdict::*;
        assert_eq!(reason(&[RejectMetric, RejectMetric], 2), Some(CloseReason::Budget));
        assert_eq!(reason(&[RejectMetric, RejectMetric], 3), None);
        // A crash still consumed an iteration.
        assert_eq!(reason(&[Keep, Crash], 2), Some(CloseReason::Budget));
    }

    #[test]
    fn five_without_a_keep_close_as_stalled() {
        use Verdict::*;
        assert_eq!(reason(&[RejectMetric; 5], 100), Some(CloseReason::Stalled));
        assert_eq!(reason(&[RejectMetric, RejectMetric, RejectMetric, RejectMetric, Keep], 100), None);
        assert_eq!(reason(&[Keep, RejectMetric, RejectMetric, RejectMetric, RejectMetric], 100), None);
        // Crash and invalid are not verdicts about the candidate, and `revise` has not concluded.
        assert_eq!(reason(&[Crash, Invalid, RejectMetric, RejectMetric], 100), None);
    }

    #[test]
    fn two_conclusive_gate_failures_close_as_stalled() {
        use Verdict::*;
        assert_eq!(reason(&[RejectGate, RejectGate], 100), Some(CloseReason::Stalled));
        assert_eq!(reason(&[RejectGate, RejectMetric, RejectGate], 100), None);
        assert_eq!(reason(&[RejectGate, Keep, RejectGate], 100), None);
    }

    #[test]
    fn seconds_budget_closes_as_budget() {
        let mut state = generation_with(&[], 100);
        state.generations.get_mut("g1").unwrap().budget.max_seconds = 60;
        let opened = OffsetDateTime::parse(&state.generations["g1"].opened_at, &Rfc3339).unwrap();
        assert_eq!(stop_reason(&state, "g1", opened + Duration::seconds(59), None), None);
        assert_eq!(
            stop_reason(&state, "g1", opened + Duration::seconds(61), None),
            Some(CloseReason::Budget)
        );
        assert_eq!(stop_reason(&state, "missing", opened, None), None);
    }

    #[test]
    fn a_kept_candidate_at_the_target_closes_as_target() {
        // The helper measures every candidate at 100 ms; the target is met exactly.
        let state = generation_with(&[Verdict::Keep], 100);
        let at_target = objective(Some(100.0));
        assert_eq!(
            stop_reason(&state, "g1", OffsetDateTime::now_utc(), Some(&at_target)),
            Some(CloseReason::Target)
        );
        assert!(target_reached(&state, &state.generations["g1"], &at_target));
        // Short of the target the generation goes on, and without a target the rule never
        // fires.
        let below_target = objective(Some(99.0));
        assert_eq!(stop_reason(&state, "g1", OffsetDateTime::now_utc(), Some(&below_target)), None);
        assert!(!target_reached(&state, &state.generations["g1"], &objective(None)));
    }

    #[test]
    fn only_a_keep_triggers_the_target() {
        // The metric reaches the target, but the gate failed: revise, not keep.
        let state = generation_with(&[Verdict::Revise], 100);
        let objective = objective(Some(100.0));
        assert_eq!(stop_reason(&state, "g1", OffsetDateTime::now_utc(), Some(&objective)), None);
    }

    #[test]
    fn the_target_rule_is_checked_before_the_budget() {
        // One iteration is allowed and it keeps at the target: target, not budget.
        let state = generation_with(&[Verdict::Keep], 1);
        let objective = objective(Some(100.0));
        assert_eq!(
            stop_reason(&state, "g1", OffsetDateTime::now_utc(), Some(&objective)),
            Some(CloseReason::Target)
        );
    }

    #[test]
    fn reaches_follows_the_direction() {
        use Direction::*;
        assert!(reaches(2.0, 2.0, Higher));
        assert!(reaches(3.0, 2.0, Higher));
        assert!(!reaches(1.9, 2.0, Higher));
        assert!(reaches(2.0, 2.0, Lower));
        assert!(reaches(1.0, 2.0, Lower));
        assert!(!reaches(2.1, 2.0, Lower));
    }

    #[test]
    fn the_loop_stops_for_the_first_reason_that_applies() {
        use LoopStop::*;
        let open = generation_with(&[], 100);
        let closed = {
            let mut state = open.clone();
            fold::apply(
                &mut state,
                &Event::with_generation(
                    Some("g1".into()),
                    EventBody::GenerationClosed(GenerationClosed { reason: CloseReason::Human }),
                )
                .unwrap(),
            )
            .unwrap();
            state
        };
        assert_eq!(loop_stop(&closed, 0, 0, None), Some(Closed));
        assert_eq!(loop_stop(&State::default(), 0, 0, None), Some(Closed));
        assert_eq!(loop_stop(&open, 0, 0, None), None);
        assert_eq!(loop_stop(&open, 3, 3, Some(3)), Some(Runs));
        assert_eq!(loop_stop(&open, 5, REFUSAL_LIMIT, Some(5)), Some(Runs));
        assert_eq!(loop_stop(&open, 5, REFUSAL_LIMIT, None), Some(Refusals));
        assert_eq!(loop_stop(&open, 4, 4, None), None);
        assert_eq!(loop_stop(&open, 1, 0, None), None);
    }

    #[test]
    fn a_closed_generation_counts_no_further_seconds() {
        let open = generation_with(&[Verdict::Keep], 5);
        let opened_at = OffsetDateTime::parse(&open.generations["g1"].opened_at, &Rfc3339).unwrap();
        let mut event = Event::with_generation(
            Some("g1".into()),
            EventBody::GenerationClosed(GenerationClosed { reason: CloseReason::Human }),
        )
        .unwrap();
        event.at = (opened_at + Duration::seconds(10)).format(&Rfc3339).unwrap();
        let closed = {
            let mut state = open.clone();
            fold::apply(&mut state, &event).unwrap();
            state
        };
        let generation = closed.generations.get("g1").unwrap();
        let (_, at_close) = budget_used(&closed, generation, opened_at + Duration::seconds(10));
        let (_, much_later) = budget_used(&closed, generation, opened_at + Duration::seconds(500));
        assert_eq!(at_close, 10);
        assert_eq!(much_later, 10);
    }
}
