//! The single transition function: fold one event into state, rejecting illegal orderings.

use std::collections::BTreeMap;

use crate::event::{Event, EventBody};
use crate::state::{
    BaselineEpoch, Candidate, CandidateStatus, Generation, GenerationStatus, Scope, State,
};

/// Apply one event. The caller is responsible for appending it to the log only if this succeeds.
pub fn apply(state: &mut State, event: &Event) -> crate::Result<()> {
    match &event.body {
        EventBody::GenerationOpened(payload) => {
            if state.current_generation.is_some() {
                return Err(crate::Error::State("a generation is already open".into()));
            }
            if state.generations.contains_key(&payload.id) {
                return Err(crate::Error::State(format!(
                    "generation {} already exists",
                    payload.id
                )));
            }
            if event.generation.as_deref() != Some(payload.id.as_str()) {
                return Err(crate::Error::State(
                    "generationOpened must carry its own id".into(),
                ));
            }
            state.current_generation = Some(payload.id.clone());
            state.generations.insert(
                payload.id.clone(),
                Generation {
                    id: payload.id.clone(),
                    status: GenerationStatus::Open,
                    class: payload.class,
                    spec_hash: payload.spec_hash.clone(),
                    oracle_hash: payload.oracle_hash.clone(),
                    gate_hash: payload.gate_hash.clone(),
                    base_commit: payload.base_commit.clone(),
                    baseline_epochs: Vec::new(),
                    budget: payload.budget.clone(),
                    scope: payload.scope.clone(),
                    close_reason: None,
                    opened_at: event.at.clone(),
                },
            );
            // harness-design.md 9.3: a new generation resets the frontier.
            state.frontier = None;
        }
        EventBody::GenerationClosed(payload) => {
            let generation = open_generation_mut(state, event)?;
            if generation.baseline_epochs.is_empty() {
                return Err(crate::Error::State(
                    "cannot close a generation before a baseline measurement".into(),
                ));
            }
            generation.status = GenerationStatus::Closed;
            generation.close_reason = Some(payload.reason);
            state.current_generation = None;
        }
        EventBody::BaselineMeasured(payload) => {
            let generation = open_generation_mut(state, event)?;
            if payload.reps == 0 {
                return Err(crate::Error::State("baseline reps must be positive".into()));
            }
            if generation.baseline_epochs.iter().any(|e| e.epoch == payload.epoch) {
                return Err(crate::Error::State(format!(
                    "baseline epoch {} already exists",
                    payload.epoch
                )));
            }
            let mut seen = BTreeMap::new();
            for metric in &payload.metrics {
                if seen.insert(metric.name.clone(), ()).is_some() {
                    return Err(crate::Error::State(format!(
                        "duplicate baseline metric {}",
                        metric.name
                    )));
                }
                if !payload.mad.contains_key(&metric.name) {
                    return Err(crate::Error::State(format!(
                        "baseline metric {} has no MAD",
                        metric.name
                    )));
                }
            }
            generation.baseline_epochs.push(BaselineEpoch {
                epoch: payload.epoch,
                reps: payload.reps,
                metrics: payload.metrics.clone(),
                mad: payload.mad.clone(),
                model_state: payload.model_state.clone(),
            });
        }
        EventBody::CandidateProposed(payload) => {
            let generation = open_generation(state, event)?;
            if state.candidates.contains_key(&payload.id) {
                return Err(crate::Error::State(format!(
                    "candidate {} already exists",
                    payload.id
                )));
            }
            if payload.commit.is_empty() {
                return Err(crate::Error::State("candidate commit is empty".into()));
            }
            for reference in [&payload.parent, &payload.revises].into_iter().flatten() {
                match state.candidates.get(reference) {
                    Some(candidate) if candidate.generation == generation.id => {}
                    Some(_) => {
                        return Err(crate::Error::State(format!(
                            "candidate {reference} belongs to another generation"
                        )));
                    }
                    None => {
                        return Err(crate::Error::State(format!(
                            "unknown candidate reference {reference}"
                        )));
                    }
                }
            }
            let seq = state
                .candidates
                .values()
                .filter(|candidate| candidate.generation == generation.id)
                .count() as u32
                + 1;
            state.candidates.insert(
                payload.id.clone(),
                Candidate {
                    id: payload.id.clone(),
                    generation: generation.id.clone(),
                    commit: payload.commit.clone(),
                    parent: payload.parent.clone(),
                    revises: payload.revises.clone(),
                    status: CandidateStatus::Proposed,
                    metrics: Vec::new(),
                    gate: None,
                    baseline_epoch: None,
                    seq,
                },
            );
        }
        EventBody::CandidateMeasured(payload) => {
            open_generation(state, event)?;
            let generation_id = event.generation.clone().expect("checked");
            let generation = state.generations.get(&generation_id).expect("checked");
            if !generation
                .baseline_epochs
                .iter()
                .any(|e| e.epoch == payload.baseline_epoch)
            {
                return Err(crate::Error::State(format!(
                    "unknown baseline epoch {}",
                    payload.baseline_epoch
                )));
            }
            let candidate = candidate_mut(state, &payload.id, &generation_id)?;
            if candidate.status != CandidateStatus::Proposed {
                return Err(crate::Error::State(format!(
                    "candidate {} is not awaiting measurement",
                    payload.id
                )));
            }
            candidate.metrics = payload.metrics.clone();
            candidate.gate = Some(payload.gate.clone());
            candidate.baseline_epoch = Some(payload.baseline_epoch);
            candidate.status = CandidateStatus::Measured;
        }
        EventBody::CandidateVerdict(payload) => {
            let generation = open_generation(state, event)?;
            let generation_id = event.generation.clone().expect("checked");
            let verdict = payload.verdict;
            // harness-design.md 4: a gate failure is revised up to the cap, then it is final.
            let capped =
                state.revision_depth(&payload.id) >= generation.budget.revision_cap as usize;
            let candidate = candidate_mut(state, &payload.id, &generation_id)?;
            let unmeasured = matches!(verdict, crate::state::Verdict::Keep
                | crate::state::Verdict::RejectMetric
                | crate::state::Verdict::Revise
                | crate::state::Verdict::RejectGate);
            if unmeasured && candidate.status != CandidateStatus::Measured {
                return Err(crate::Error::State(format!(
                    "candidate {} has not been measured",
                    payload.id
                )));
            }
            if !unmeasured && candidate.status != CandidateStatus::Proposed {
                return Err(crate::Error::State(format!(
                    "candidate {} is not awaiting execution",
                    payload.id
                )));
            }
            match (verdict, capped) {
                (crate::state::Verdict::Revise, true) => {
                    return Err(crate::Error::State(format!(
                        "candidate {} reached the revision cap; its gate failure is final",
                        payload.id
                    )));
                }
                (crate::state::Verdict::RejectGate, false) => {
                    return Err(crate::Error::State(format!(
                        "candidate {} fails the gate with revisions left; record revise",
                        payload.id
                    )));
                }
                _ => {}
            }
            candidate.status = verdict.into();
            if verdict == crate::state::Verdict::Keep {
                state.frontier = Some(payload.id.clone());
            }
        }
        EventBody::ScopeChanged(payload) => {
            let generation = open_generation_mut(state, event)?;
            validate_scope(&payload.scope)?;
            generation.scope = payload.scope.clone();
        }
    }
    Ok(())
}

fn open_generation<'a>(state: &'a State, event: &Event) -> crate::Result<&'a Generation> {
    let id = event
        .generation
        .as_deref()
        .ok_or_else(|| crate::Error::State("event has no generation".into()))?;
    if state.current_generation.as_deref() != Some(id) {
        return Err(crate::Error::State(format!(
            "generation {id} is not open"
        )));
    }
    state
        .generations
        .get(id)
        .ok_or_else(|| crate::Error::State(format!("unknown generation {id}")))
}

fn open_generation_mut<'a>(
    state: &'a mut State,
    event: &Event,
) -> crate::Result<&'a mut Generation> {
    let id = event
        .generation
        .clone()
        .ok_or_else(|| crate::Error::State("event has no generation".into()))?;
    if state.current_generation.as_deref() != Some(id.as_str()) {
        return Err(crate::Error::State(format!("generation {id} is not open")));
    }
    state
        .generations
        .get_mut(&id)
        .ok_or_else(|| crate::Error::State(format!("unknown generation {id}")))
}

fn candidate_mut<'a>(
    state: &'a mut State,
    id: &str,
    generation: &str,
) -> crate::Result<&'a mut Candidate> {
    let candidate = state
        .candidates
        .get_mut(id)
        .ok_or_else(|| crate::Error::State(format!("unknown candidate {id}")))?;
    if candidate.generation != generation {
        return Err(crate::Error::State(format!(
            "candidate {id} belongs to another generation"
        )));
    }
    Ok(candidate)
}

fn validate_scope(scope: &Scope) -> crate::Result<()> {
    for path in &scope.current {
        if !scope.universe.contains(path) {
            return Err(crate::Error::State(format!(
                "scope path {path} is outside the declared universe"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::*;
    use crate::result::{GateResult, GateStatus, Metric};
    use crate::state::{Budget, CloseReason, ModelState, TransformClass};

    fn open() -> (State, Event) {
        let event = Event::with_generation(
            Some("g1".into()),
            EventBody::GenerationOpened(GenerationOpened {
                id: "g1".into(),
                class: TransformClass::Tune,
                spec_hash: "s".into(),
                oracle_hash: "o".into(),
                gate_hash: "g".into(),
                base_commit: "abc".into(),
                budget: Budget::default(),
                scope: Scope { universe: vec!["src".into()], current: vec![] },
            }),
        )
        .unwrap();
        let mut state = State::default();
        apply(&mut state, &event).unwrap();
        (state, event)
    }

    fn baseline(state: &mut State) {
        apply(
            state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::BaselineMeasured(BaselineMeasured {
                    epoch: 0,
                    reps: 5,
                    metrics: vec![Metric {
                        name: "ms".into(),
                        value: 100.0,
                        unit: Some("ms".into()),
                        direction: crate::result::Direction::Lower,
                    }],
                    mad: [("ms".to_string(), 1.0)].into(),
                    model_state: ModelState::Unloaded,
                }),
            )
            .unwrap(),
        )
        .unwrap();
    }

    fn propose(state: &mut State, id: &str) {
        apply(
            state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::CandidateProposed(CandidateProposed {
                    id: id.into(),
                    commit: format!("commit-{id}"),
                    parent: None,
                    revises: None,
                }),
            )
            .unwrap(),
        )
        .unwrap();
    }

    fn measure(state: &mut State, id: &str, ms: f64) {
        apply(
            state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::CandidateMeasured(CandidateMeasured {
                    id: id.into(),
                    metrics: vec![Metric {
                        name: "ms".into(),
                        value: ms,
                        unit: Some("ms".into()),
                        direction: crate::result::Direction::Lower,
                    }],
                    gate: GateResult { status: GateStatus::Pass, failures: vec![] },
                    baseline_epoch: 0,
                }),
            )
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn keep_moves_frontier() {
        let (mut state, _) = open();
        baseline(&mut state);
        propose(&mut state, "c1");
        measure(&mut state, "c1", 50.0);
        apply(
            &mut state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::CandidateVerdict(CandidateVerdict {
                    id: "c1".into(),
                    verdict: crate::state::Verdict::Keep,
                }),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(state.frontier.as_deref(), Some("c1"));
        assert_eq!(state.candidates["c1"].status, CandidateStatus::Keep);
    }

    #[test]
    fn generation_close_is_terminal() {
        let (mut state, _) = open();
        baseline(&mut state);
        apply(
            &mut state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::GenerationClosed(GenerationClosed { reason: CloseReason::Human }),
            )
            .unwrap(),
        )
        .unwrap();
        let result = apply(
            &mut state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::CandidateProposed(CandidateProposed {
                    id: "c1".into(),
                    commit: "commit-c1".into(),
                    parent: None,
                    revises: None,
                }),
            )
            .unwrap(),
        );
        assert!(result.is_err());
        assert!(state.candidates.is_empty());
    }

    #[test]
    fn scope_cannot_leave_universe() {
        let (mut state, _) = open();
        let result = apply(
            &mut state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::ScopeChanged(ScopeChanged {
                    scope: Scope { universe: vec!["src".into()], current: vec!["other".into()] },
                }),
            )
            .unwrap(),
        );
        assert!(result.is_err());
    }

    fn verdict(state: &mut State, id: &str, verdict: crate::state::Verdict) -> crate::Result<()> {
        apply(
            state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::CandidateVerdict(CandidateVerdict { id: id.into(), verdict }),
            )
            .unwrap(),
        )
    }

    fn propose_revision(state: &mut State, id: &str, revises: &str) {
        apply(
            state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::CandidateProposed(CandidateProposed {
                    id: id.into(),
                    commit: format!("commit-{id}"),
                    parent: Some(revises.into()),
                    revises: Some(revises.into()),
                }),
            )
            .unwrap(),
        )
        .unwrap();
    }

    /// harness-design.md 4: a gate failure is `revise` until the cap, then it is final.
    #[test]
    fn gate_failure_is_revised_until_the_cap() {
        let (mut state, _) = open();
        baseline(&mut state);
        let mut previous = "c1".to_string();
        propose(&mut state, &previous);
        for depth in 0..=2 {
            measure(&mut state, &previous, 50.0);
            assert_eq!(state.revision_depth(&previous), depth);
            let final_failure = depth == 2;
            assert_eq!(
                verdict(&mut state, &previous, crate::state::Verdict::Revise).is_err(),
                final_failure
            );
            assert_eq!(
                verdict(&mut state, &previous, crate::state::Verdict::RejectGate).is_err(),
                !final_failure
            );
            if !final_failure {
                assert_eq!(state.candidates[&previous].status, CandidateStatus::Revise);
                assert_eq!(state.frontier, None);
                let next = format!("r{depth}");
                propose_revision(&mut state, &next, &previous);
                previous = next;
            }
        }
        assert_eq!(state.candidates[&previous].status, CandidateStatus::RejectGate);
        assert_eq!(state.candidates_of("g1").len(), 3);
        assert_eq!(state.candidates[&previous].seq, 3);
    }

    /// harness-design.md 9.3: a new generation starts with an empty frontier.
    #[test]
    fn new_generation_resets_the_frontier() {
        let (mut state, _) = open();
        baseline(&mut state);
        propose(&mut state, "c1");
        measure(&mut state, "c1", 50.0);
        verdict(&mut state, "c1", crate::state::Verdict::Keep).unwrap();
        assert_eq!(state.frontier.as_deref(), Some("c1"));
        apply(
            &mut state,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::GenerationClosed(GenerationClosed { reason: CloseReason::Human }),
            )
            .unwrap(),
        )
        .unwrap();

        let opened = Event::with_generation(
            Some("g2".into()),
            EventBody::GenerationOpened(GenerationOpened {
                id: "g2".into(),
                class: TransformClass::Tune,
                spec_hash: "s".into(),
                oracle_hash: "o".into(),
                gate_hash: "g".into(),
                base_commit: "abc".into(),
                budget: Budget::default(),
                scope: Scope { universe: vec!["src".into()], current: vec![] },
            }),
        )
        .unwrap();
        let opened_at = opened.at.clone();
        apply(&mut state, &opened).unwrap();
        assert_eq!(state.frontier, None);
        assert_eq!(state.generations["g2"].opened_at, opened_at);

        // The kept candidate of the old generation is no parent in the new one.
        let result = apply(
            &mut state,
            &Event::with_generation(
                Some("g2".into()),
                EventBody::CandidateProposed(CandidateProposed {
                    id: "c2".into(),
                    commit: "commit-c2".into(),
                    parent: Some("c1".into()),
                    revises: None,
                }),
            )
            .unwrap(),
        );
        assert!(result.is_err());
    }
}
