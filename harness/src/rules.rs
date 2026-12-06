//! Stop rules of the operational planner (harness-design.md 7, 8.3 "close").
//! Pure functions over state; nothing here runs a measurement.

use harness_core::state::{CandidateStatus, CloseReason, Generation, State};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// "keep なし K = 5"
const NO_KEEP_LIMIT: usize = 5;
/// "同じ方向の gate 失敗 2 回"
const GATE_FAILURE_LIMIT: usize = 2;

/// Iterations (proposed candidates) and seconds since the generation opened.
/// Tokens are not counted: the proposer that would report them does not exist yet.
pub fn budget_used(state: &State, generation: &Generation, now: OffsetDateTime) -> (usize, u64) {
    let iterations = state.candidates_of(&generation.id).len();
    let seconds = OffsetDateTime::parse(&generation.opened_at, &Rfc3339)
        .map(|opened| (now - opened).whole_seconds().max(0) as u64)
        .unwrap_or(0);
    (iterations, seconds)
}

/// Why the generation must close, or None while it may continue.
pub fn stop_reason(state: &State, generation: &str, now: OffsetDateTime) -> Option<CloseReason> {
    let generation = match state.generations.get(generation) {
        Some(generation) => generation,
        None => return None,
    };
    let (iterations, seconds) = budget_used(state, generation, now);
    if iterations >= generation.budget.max_iterations as usize
        || seconds >= generation.budget.max_seconds
    {
        return Some(CloseReason::Budget);
    }

    // Only concluded verdicts count. A crash or an invalid measurement is not the candidate's
    // doing (harness-design.md 4), and a candidate in `revise` has not concluded yet.
    let mut concluded: Vec<CandidateStatus> = state
        .candidates_of(&generation.id)
        .into_iter()
        .map(|candidate| candidate.status)
        .filter(|status| {
            matches!(
                status,
                CandidateStatus::Keep | CandidateStatus::RejectMetric | CandidateStatus::RejectGate
            )
        })
        .collect();
    concluded.reverse();
    let latest = |limit: usize| concluded.iter().take(limit).copied().collect::<Vec<_>>();
    let tail = latest(NO_KEEP_LIMIT);
    if tail.len() == NO_KEEP_LIMIT && !tail.contains(&CandidateStatus::Keep) {
        return Some(CloseReason::Stalled);
    }
    let tail = latest(GATE_FAILURE_LIMIT);
    if tail.len() == GATE_FAILURE_LIMIT && tail.iter().all(|s| *s == CandidateStatus::RejectGate) {
        return Some(CloseReason::Stalled);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::event::{
        BaselineMeasured, CandidateMeasured, CandidateProposed, CandidateVerdict, Event,
        EventBody, GenerationOpened,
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
                Verdict::RejectGate => vec![
                    (Verdict::Revise, true),
                    (Verdict::Revise, true),
                    (Verdict::RejectGate, true),
                ],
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
                    &event(EventBody::CandidateVerdict(CandidateVerdict {
                        id: id.clone(),
                        verdict,
                    })),
                )
                .unwrap();
                revises = Some(id);
            }
        }
        state
    }

    fn reason(verdicts: &[Verdict], max_iterations: u32) -> Option<CloseReason> {
        let state = generation_with(verdicts, max_iterations);
        stop_reason(&state, "g1", OffsetDateTime::now_utc())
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
        assert_eq!(stop_reason(&state, "g1", opened + Duration::seconds(59)), None);
        assert_eq!(
            stop_reason(&state, "g1", opened + Duration::seconds(61)),
            Some(CloseReason::Budget)
        );
        assert_eq!(stop_reason(&state, "missing", opened), None);
    }
}
