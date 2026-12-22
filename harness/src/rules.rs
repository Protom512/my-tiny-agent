use crate::spec::ObjectiveSpec;
use harness_core::result::Direction;
use harness_core::state::{CandidateStatus, CloseReason, Generation, State};
use harness_core::{Error, Result};
use time::OffsetDateTime;
#[cfg(test)]
use time::format_description::well_known::Rfc3339;
const NO_KEEP_LIMIT: usize = 5;
const GATE_FAILURE_LIMIT: usize = 2;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopStop { Closed,     Budget,     Runs, }
pub fn budget_used(state: &State, generation: &Generation, _now: OffsetDateTime) -> (usize, u64) {
    let iterations = state.candidates_of(&generation.id).len();
    (iterations, generation.spent_seconds.floor().max(0.0) as u64) }
pub fn stop_reason(     state: &State,     generation: &str,     now: OffsetDateTime,
    objective: Option<&ObjectiveSpec>, ) -> Option<CloseReason> {
    let generation = match state.generations.get(generation) {
        Some(generation) => generation,         None => return None,     };
    if let Some(objective) = objective
        && target_reached(state, generation, objective)
    { return Some(CloseReason::Target); }
    let (iterations, seconds) = budget_used(state, generation, now);
    if iterations >= generation.budget.max_iterations as usize || seconds >= generation.budget.max_seconds {
        return Some(CloseReason::Budget); }
    let mut concluded: Vec<CandidateStatus> = state .candidates_of(&generation.id) .into_iter()
        .map(|candidate| candidate.status) .filter(|status| { matches!(                 status,
                CandidateStatus::Keep | CandidateStatus::RejectMetric | CandidateStatus::RejectGate
                | CandidateStatus::RejectReview ) }) .collect();
    concluded.reverse();
    let latest = |limit: usize| concluded.iter().take(limit).copied().collect::<Vec<_>>();
    let tail = latest(NO_KEEP_LIMIT);
    if tail.len() == NO_KEEP_LIMIT && !tail.contains(&CandidateStatus::Keep) { return Some(CloseReason::Stalled); }
    let tail = latest(GATE_FAILURE_LIMIT);
    if tail.len() == GATE_FAILURE_LIMIT && tail.iter().all(|s| *s == CandidateStatus::RejectGate) {
        return Some(CloseReason::Stalled); }
    None }
pub fn target_reached(state: &State, generation: &Generation, objective: &ObjectiveSpec) -> bool {
    let Some(target) = objective.target else { return false; };
    state.candidates_of(&generation.id).into_iter().any(|candidate| { candidate.status == CandidateStatus::Keep
            && candidate .metrics .iter() .find(|metric| metric.name == objective.metric)
                .is_some_and(|metric| reaches(metric.value, target, objective.direction)) }) }
pub fn reaches(value: f64, target: f64, direction: Direction) -> bool { match direction {
        Direction::Higher => value >= target,         Direction::Lower => value <= target,     } }
pub fn loop_stop(     state: &State,     runs: usize,     run_limit: Option<usize>, ) -> Option<LoopStop> {
    if state.current_generation.is_none() {
        return Some(LoopStop::Closed); }
    let generation = state.current_generation.as_deref().and_then(|id| state.generations.get(id))?;
    let (iterations, seconds) = budget_used(state, generation, OffsetDateTime::now_utc());
    if iterations as u32 >= generation.budget.max_iterations || seconds >= generation.budget.max_seconds {
        return Some(LoopStop::Budget); }
    if run_limit.is_some_and(|limit| runs >= limit) { return Some(LoopStop::Runs); }
    None }
pub fn keep_awaits_promotion(state: &State, generation: &str) -> bool {
    state.frontier.as_deref().and_then(|id| state.candidates.get(id)).is_some_and(|candidate| {
        candidate.generation == generation && candidate.status == CandidateStatus::Keep }) }
pub fn check_subject(subject: &str) -> Result<()> {
    let subject = subject.trim();
    let lowered = subject.to_lowercase();
    const BANNED: [&str; 6] = ["通りました", "通過しました", "パスしました", "checks passed", "all passed", "all green"];
    if BANNED.iter().any(|needle| lowered.contains(needle)) { return Err(Error::Runner(format!(
        "commit subject reports the verdict ({subject:?}); say what changed instead"))); }
    let chars: Vec<char> = subject.chars().collect();
    if chars.windows(3).any(|window| matches!(window,
            [a, slash, c] if a.is_ascii_digit() && (*slash == '/' || *slash == '／') && c.is_ascii_digit() )) {
        return Err(Error::Runner(format!(
            "commit subject reports a score ({subject:?}); say what changed instead"))); }
    if lowered.contains("検収") && (lowered.contains("pass") || lowered.contains("パス")) {
        return Err(Error::Runner(format!(
            "commit subject reports a score ({subject:?}); say what changed instead"))); }
    const COMPLETION: [&str; 6] = ["完了しました", "完了しています", "完了です", "作業は完了", "報告します", "ご報告"];
    if COMPLETION.iter().any(|needle| lowered.contains(needle)) {
        return Err(Error::Runner(format!(
            "commit subject reports completion ({subject:?}); say what changed instead"))); }
    Ok(()) }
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
                                GateResult { status: GateStatus::Fail, failures: vec!["broken".into()], checks: None }
                            } else {
                                GateResult { status: GateStatus::Pass, failures: vec![], checks: None }
                            },
                            baseline_epoch: 0,
                            failed_checks: vec![],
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
        assert_eq!(reason(&[Keep, Crash], 2), Some(CloseReason::Budget));
    }

    #[test]
    fn five_without_a_keep_close_as_stalled() {
        use Verdict::*;
        assert_eq!(reason(&[RejectMetric; 5], 100), Some(CloseReason::Stalled));
        assert_eq!(reason(&[RejectMetric, RejectMetric, RejectMetric, RejectMetric, Keep], 100), None);
        assert_eq!(reason(&[Keep, RejectMetric, RejectMetric, RejectMetric, RejectMetric], 100), None);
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
        assert_eq!(stop_reason(&state, "g1", opened, None), None);
        state.generations.get_mut("g1").unwrap().spent_seconds = 59.0;
        assert_eq!(stop_reason(&state, "g1", opened, None), None);
        state.generations.get_mut("g1").unwrap().spent_seconds = 61.0;
        assert_eq!(stop_reason(&state, "g1", opened, None), Some(CloseReason::Budget));
        assert_eq!(stop_reason(&state, "missing", opened, None), None);
    }

    #[test]
    fn a_kept_candidate_at_the_target_closes_as_target() {
        let state = generation_with(&[Verdict::Keep], 100);
        let at_target = objective(Some(100.0));
        assert_eq!(
            stop_reason(&state, "g1", OffsetDateTime::now_utc(), Some(&at_target)),
            Some(CloseReason::Target)
        );
        assert!(target_reached(&state, &state.generations["g1"], &at_target));
        let below_target = objective(Some(99.0));
        assert_eq!(stop_reason(&state, "g1", OffsetDateTime::now_utc(), Some(&below_target)), None);
        assert!(!target_reached(&state, &state.generations["g1"], &objective(None)));
    }

    #[test]
    fn only_a_keep_triggers_the_target() {
        let state = generation_with(&[Verdict::Revise], 100);
        let objective = objective(Some(100.0));
        assert_eq!(stop_reason(&state, "g1", OffsetDateTime::now_utc(), Some(&objective)), None);
    }

    #[test]
    fn the_target_rule_is_checked_before_the_budget() {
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
        assert_eq!(loop_stop(&closed, 0, None), Some(Closed));
        assert_eq!(loop_stop(&State::default(), 0, None), Some(Closed));
        assert_eq!(loop_stop(&open, 0, None), None);
        assert_eq!(loop_stop(&open, 3, Some(3)), Some(Runs));
        assert_eq!(loop_stop(&open, 5, Some(5)), Some(Runs));
        assert_eq!(loop_stop(&open, 4, None), None);
        assert_eq!(loop_stop(&open, 1, None), None);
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
            state.generations.get_mut("g1").unwrap().spent_seconds = 10.0;
            fold::apply(&mut state, &event).unwrap();
            state
        };
        let generation = closed.generations.get("g1").unwrap();
        let (_, at_close) = budget_used(&closed, generation, opened_at + Duration::seconds(10));
        let (_, much_later) = budget_used(&closed, generation, opened_at + Duration::seconds(500));
        assert_eq!(at_close, 10);
        assert_eq!(much_later, 10);
    }

    #[test]
    fn the_subject_rule_rejects_completion_reports_and_keeps_change_notes() {
        for bad in [
            "完了しました。acceptance 5/5 を達成しています。",
            "作業は完了しています。最終確認の結果を報告します。",
            "完了です。",
            "検収チェック全部 pass しました。",
            "12/12 checks passed",
            "実装が完了しましたのでご報告します。",
        ] {
            assert!(check_subject(bad).is_err(), "should reject: {bad}"); }
        for good in [
            "epg example を examples/epg に追加する",
            "リファクタを完了させる",
            "ログ出力を env_logger に移す",
        ] {
            assert!(check_subject(good).is_ok(), "should accept: {good}"); }
    }

    #[test]
    fn five_consecutive_review_refusals_close_as_stalled() {
        use Verdict::*;
        assert_eq!(reason(&[RejectReview; 5], 100), Some(CloseReason::Stalled));
        assert_eq!(
            reason(&[RejectMetric, RejectMetric, RejectReview, RejectReview, RejectReview], 100),
            Some(CloseReason::Stalled)
        );
        assert_eq!(
            reason(&[RejectReview, RejectReview, RejectReview, RejectReview, RejectGate], 100),
            Some(CloseReason::Stalled)
        );
    }

    #[test]
    fn a_keep_after_review_refusals_resets_the_stall() {
        use Verdict::*;
        assert_eq!(reason(&[RejectReview, RejectReview, RejectReview, RejectReview, Keep], 100), None);
        assert_eq!(
            reason(&[RejectReview, Keep, RejectReview, RejectReview, RejectReview], 100),
            None
        );
    }
}
