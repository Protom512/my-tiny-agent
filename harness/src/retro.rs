use std::path::Path;
use harness_core::event::{Event, EventBody};
use harness_core::state::Verdict;
use harness_core::{Error, Result};
use serde::Serialize;
use crate::lab::Lab;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetroReport {
    pub generation_id: String,
    pub close_reason: Option<String>,
    pub candidate_total: u64,
    pub verdicts: VerdictCounts,
    pub stage_seconds: StageSeconds,
    pub promoted: bool,
    pub classification: Classification,
    pub unobservable_intervals: Vec<UnobservableInterval>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerdictCounts {
    pub keep: u64,
    pub reject_metric: u64,
    pub revise: u64,
    pub reject_gate: u64,
    pub refusal: u64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageSeconds { pub spent: f64 }
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Classification {
    pub mechanism_failure: u64,
    pub rejected_by_judgment: u64,
    pub disconnect: u64,
    pub unobservable: u64,
    pub unclassified: u64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnobservableInterval {
    pub from_event: String,
    pub to_event: String,
    pub seconds: f64,
}
const MECHANISM_REASONS: [&str; 7] = [
    "worker timed out",
    "worker was silent",
    "worker exited with code",
    "worker moved HEAD",
    "worker edited the repository's configuration",
    "worker edited out of scope",
    "worker left no changes",
];
pub fn run(lab_root: &Path, generation: Option<&str>) -> Result<String> {
    let lab = Lab::new(lab_root);
    let report = aggregate(lab_root, generation)?;
    let json = serde_json::to_string_pretty(&report)?;
    std::fs::write(lab.root().join("retro.md"), markdown(&report, &json))?;
    Ok(json)
}
pub fn aggregate(lab_root: &Path, generation: Option<&str>) -> Result<RetroReport> {
    let lab = Lab::new(lab_root);
    let events = harness_core::log::load(&lab.events())?;
    let generation_id = match generation {
        Some(id) => id.to_string(),
        None => last_closed(&events).ok_or_else(|| {
            Error::Runner(format!("{} holds no closed generation to look back on", lab.root().display()))
        })?,
    };
    Ok(aggregate_of(&generation_id, &events))
}
fn last_closed(events: &[Event]) -> Option<String> {
    events.iter().rev().find_map(|event| match event.body {
        EventBody::GenerationClosed { .. } => event.generation.clone(),
        _ => None,
    })
}
fn aggregate_of(generation_id: &str, events: &[Event]) -> RetroReport {
    let mut report = RetroReport {
        generation_id: generation_id.to_string(),
        close_reason: None,
        candidate_total: 0,
        verdicts: VerdictCounts { keep: 0, reject_metric: 0, revise: 0, reject_gate: 0, refusal: 0 },
        stage_seconds: StageSeconds { spent: 0.0 },
        promoted: false,
        classification: Classification {
            mechanism_failure: 0,
            rejected_by_judgment: 0,
            disconnect: 0,
            unobservable: 0,
            unclassified: 0,
        },
        unobservable_intervals: Vec::new(),
    };
    for event in events.iter().filter(|event| event.generation.as_deref() == Some(generation_id)) {
        match &event.body {
            EventBody::GenerationClosed(payload) => {
                let reason = crate::worker::word(payload.reason);
                report.promoted = reason == "promoted";
                report.close_reason = Some(reason);
            }
            EventBody::CandidateProposed(_) => report.candidate_total += 1,
            EventBody::CandidateVerdict(payload) => match payload.verdict {
                Verdict::Keep => report.verdicts.keep += 1,
                Verdict::RejectMetric => report.verdicts.reject_metric += 1,
                Verdict::Revise => report.verdicts.revise += 1,
                Verdict::RejectGate => report.verdicts.reject_gate += 1,
                Verdict::Crash | Verdict::Invalid => report.classification.mechanism_failure += 1,
                Verdict::Undiscriminated | Verdict::RejectReview => report.classification.rejected_by_judgment += 1,
            },
            EventBody::ProposalRefused(payload) => {
                report.verdicts.refusal += 1;
                if MECHANISM_REASONS.iter().any(|prefix| payload.reason.starts_with(prefix)) {
                    report.classification.mechanism_failure += 1;
                } else {
                    report.classification.unclassified += 1;
                }
            }
            EventBody::BudgetSpent(payload) => report.stage_seconds.spent += payload.seconds,
            _ => {}
        }
    }
    if report.verdicts.keep > 0 && !report.promoted { report.classification.disconnect += 1; }
    report
}
fn markdown(report: &RetroReport, json: &str) -> String {
    format!(
        "# retro {}\n\n- verdicts は CandidateVerdict の keep / rejectMetric / revise / rejectGate と ProposalRefused の refusal の件数である。refusal は機構の失敗に数え、verdicts 側の件数とは別集計である。\n- crash と invalid は verdicts に入れず機構の失敗に、undiscriminated は判定による破棄に数える。分類は排他で、優先順は 機構の失敗 > 判定による破棄 > 記録と消費の断絶 である。\n- stageSeconds は BudgetSpent の合計だけを spent に出す。propose / prove / oracle の段階別分割はイベントから確定できず、段階別中央値の基準がないため観測不能区間の判定は行わない。\n\n```json\n{json}\n```\n",
        report.generation_id
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("harness-retro-{}", uuid::Uuid::new_v4()))
    }

    fn write_fixture(root: &Path, events: &[&str]) {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join("events.jsonl"), events.join("\n") + "\n").unwrap();
    }

    fn event(id: &str, at: &str, generation: &str, kind: &str, payload: &str) -> String {
        format!(
            r#"{{"schemaVersion":1,"eventId":"{id}","at":"{at}","generation":"{generation}","type":"{kind}","payload":{payload}}}"#
        )
    }

    fn fixture(root: &Path) {
        write_fixture(
            root,
            &[
                &event(
                    "e01",
                    "2026-12-01T00:00:00Z",
                    "g1",
                    "generation_opened",
                    r#"{"id":"g1","class":"tune","specHash":"s","oracleHash":"o","gateHash":"g","baseCommit":"abc","budget":{"maxIterations":10,"maxSeconds":60,"maxTokens":1000,"revisionCap":2},"scope":{"universe":["result.json"],"current":["result.json"]}}"#,
                ),
                &event("e02", "2026-12-01T00:01:00Z", "g1", "budget_spent", r#"{"seconds":1.5}"#),
                &event("e03", "2026-12-01T00:02:00Z", "g1", "candidate_proposed", r#"{"id":"c1","commit":"aaa"}"#),
                &event(
                    "e04",
                    "2026-12-01T00:03:00Z",
                    "g1",
                    "candidate_verdict",
                    r#"{"id":"c1","verdict":"reject_metric"}"#,
                ),
                &event("e05", "2026-12-01T00:04:00Z", "g1", "budget_spent", r#"{"seconds":2.0}"#),
                &event("e06", "2026-12-01T00:05:00Z", "g1", "candidate_proposed", r#"{"id":"c2","commit":"bbb"}"#),
                &event("e07", "2026-12-01T00:06:00Z", "g1", "candidate_verdict", r#"{"id":"c2","verdict":"crash"}"#),
                &event(
                    "e08",
                    "2026-12-01T00:07:00Z",
                    "g1",
                    "proposal_refused",
                    r#"{"reason":"worker timed out after 3s"}"#,
                ),
                &event("e09", "2026-12-01T00:08:00Z", "g1", "budget_spent", r#"{"seconds":0.5}"#),
                &event(
                    "e10",
                    "2026-12-01T00:09:00Z",
                    "g1",
                    "proposal_refused",
                    r#"{"reason":"agent declined the task"}"#,
                ),
                &event("e11", "2026-12-01T00:10:00Z", "g1", "candidate_proposed", r#"{"id":"c3","commit":"ccc"}"#),
                &event("e12", "2026-12-01T00:11:00Z", "g1", "candidate_verdict", r#"{"id":"c3","verdict":"keep"}"#),
                &event(
                    "e13",
                    "2026-12-01T00:12:00Z",
                    "g1",
                    "generation_closed",
                    r#"{"reason":"stalled"}"#,
                ),
                &event(
                    "e14",
                    "2026-12-01T00:13:00Z",
                    "g2",
                    "candidate_proposed",
                    r#"{"id":"c4","commit":"ddd"}"#,
                ),
                &event("e15", "2026-12-01T00:14:00Z", "g2", "candidate_verdict", r#"{"id":"c4","verdict":"keep"}"#),
                &event(
                    "e16",
                    "2026-12-01T00:15:00Z",
                    "g2",
                    "generation_closed",
                    r#"{"reason":"promoted"}"#,
                ),
            ],
        );
    }

    const GOLDEN_G1: &str = r#"{
  "generationId": "g1",
  "closeReason": "stalled",
  "candidateTotal": 3,
  "verdicts": {
    "keep": 1,
    "rejectMetric": 1,
    "revise": 0,
    "rejectGate": 0,
    "refusal": 2
  },
  "stageSeconds": {
    "spent": 4.0
  },
  "promoted": false,
  "classification": {
    "mechanismFailure": 2,
    "rejectedByJudgment": 0,
    "disconnect": 1,
    "unobservable": 0,
    "unclassified": 1
  },
  "unobservableIntervals": []
}"#;

    const GOLDEN_G2: &str = r#"{
  "generationId": "g2",
  "closeReason": "promoted",
  "candidateTotal": 1,
  "verdicts": {
    "keep": 1,
    "rejectMetric": 0,
    "revise": 0,
    "rejectGate": 0,
    "refusal": 0
  },
  "stageSeconds": {
    "spent": 0.0
  },
  "promoted": true,
  "classification": {
    "mechanismFailure": 0,
    "rejectedByJudgment": 0,
    "disconnect": 0,
    "unobservable": 0,
    "unclassified": 0
  },
  "unobservableIntervals": []
}"#;

    #[test]
    fn the_last_closed_generation_is_aggregated_as_hand_computed() {
        let root = temp_root();
        fixture(&root);
        assert_eq!(run(&root, None).unwrap(), GOLDEN_G2);
        assert_eq!(run(&root, Some("g1")).unwrap(), GOLDEN_G1);
        let document = fs::read_to_string(root.join("retro.md")).unwrap();
        assert!(document.contains(GOLDEN_G1), "{document}");
        assert!(document.contains("観測不能区間の判定は行わない"), "{document}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn running_twice_writes_identical_bytes() {
        let root = temp_root();
        fixture(&root);
        let first = run(&root, Some("g1")).unwrap();
        let first_document = fs::read(root.join("retro.md")).unwrap();
        let second = run(&root, Some("g1")).unwrap();
        let second_document = fs::read(root.join("retro.md")).unwrap();
        assert_eq!(first, second);
        assert_eq!(first_document, second_document);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_log_without_a_close_has_nothing_to_look_back_on() {
        let root = temp_root();
        write_fixture(&root, &[&event("e01", "2026-12-01T00:00:00Z", "g1", "budget_spent", r#"{"seconds":1.0}"#)]);
        let error = aggregate(&root, None).unwrap_err().to_string();
        assert!(error.contains("no closed generation"), "{error}");
        fs::remove_dir_all(root).unwrap();
    }
}
