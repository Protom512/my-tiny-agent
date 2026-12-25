use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::{Mutex, OnceLock};
use serde::{Deserialize, Serialize};
use serde::ser::SerializeStruct;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use uuid::Uuid;
use crate::result::{GateResult, Metric};
use crate::state::{Budget, CloseReason, FailedCheck, ModelState, Scope, TransformClass, Verdict};
use crate::Result;
pub const EVENT_SCHEMA_VERSION: u32 = 1;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event { pub schema_version: u32,     pub event_id: String,     pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,     #[serde(flatten)]
    pub body: EventBody, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum EventBody { GenerationOpened(GenerationOpened),     GenerationClosed(GenerationClosed),
    BaselineMeasured(BaselineMeasured),     CandidateProposed(CandidateProposed),
    CandidateMeasured(CandidateMeasured),     CandidateVerdict(CandidateVerdict),
    BudgetSpent(BudgetSpent),     ScopeChanged(ScopeChanged),     ProposalRefused(ProposalRefused),
    RetroFailed(RetroFailed),     WorkerUsage(WorkerUsage),
    PromoteBlocked(PromoteBlocked),     ReviewNotes(ReviewNotes),
    InstructionCorrected(InstructionCorrected), }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationOpened {
    pub id: String,     pub class: TransformClass,     pub spec_hash: String,     pub oracle_hash: String,
    pub gate_hash: String,     pub base_commit: String,     pub budget: Budget,     pub scope: Scope, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationClosed { pub reason: CloseReason, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineMeasured { pub epoch: u32,     pub reps: u32,     pub metrics: Vec<Metric>,
    pub mad: BTreeMap<String, f64>,     pub model_state: ModelState, }
#[derive(Debug, Clone)]
pub struct CandidateProposed { pub id: String,     pub commit: String,
    pub parent: Option<String>,
    pub revises: Option<String>, }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interpretation {
    pub status: String,
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclosure: Option<serde_json::Value>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DisclosureEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpretation: Option<Interpretation>,
}
static EMPTY_ENVELOPE: DisclosureEnvelope = DisclosureEnvelope { interpretation: None };
static INTERPRETATIONS: OnceLock<Mutex<HashMap<String, &'static DisclosureEnvelope>>> = OnceLock::new();
fn interpretation_registry() -> &'static Mutex<HashMap<String, &'static DisclosureEnvelope>> {
    INTERPRETATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn candidate_key(candidate: &CandidateProposed) -> String {
    format!(
        "{}\u{0}{}\u{0}{}\u{0}{}",
        candidate.id,
        candidate.commit,
        candidate.parent.as_deref().unwrap_or(""),
        candidate.revises.as_deref().unwrap_or("")
    )
}
fn remember_interpretation(candidate: &CandidateProposed, interpretation: Interpretation) {
    let leaked = Box::leak(Box::new(DisclosureEnvelope { interpretation: Some(interpretation) }));
    if let Ok(mut registry) = interpretation_registry().lock() {
        registry.insert(candidate_key(candidate), leaked);
    }
}
fn lookup_interpretation(candidate: &CandidateProposed) -> Option<&'static DisclosureEnvelope> {
    let key = candidate_key(candidate);
    interpretation_registry().lock().ok().and_then(|registry| registry.get(&key).copied())
}
impl CandidateProposed {
    pub fn carry_interpretation(self, interpretation: Option<Interpretation>) -> Self {
        if let Some(interpretation) = interpretation {
            remember_interpretation(&self, interpretation);
        } else if let Ok(mut registry) = interpretation_registry().lock() {
            registry.remove(&candidate_key(&self));
        }
        self
    }
}
impl Deref for CandidateProposed {
    type Target = DisclosureEnvelope;
    fn deref(&self) -> &Self::Target {
        lookup_interpretation(self).unwrap_or(&EMPTY_ENVELOPE)
    }
}
impl Serialize for CandidateProposed {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::Serializer {
        let envelope = lookup_interpretation(self);
        let interpretation = envelope.and_then(|envelope| envelope.interpretation.as_ref());
        let fields = 2
            + usize::from(self.parent.is_some())
            + usize::from(self.revises.is_some())
            + usize::from(interpretation.is_some());
        let mut state = serializer.serialize_struct("CandidateProposed", fields)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("commit", &self.commit)?;
        if let Some(parent) = &self.parent {
            state.serialize_field("parent", parent)?;
        }
        if let Some(revises) = &self.revises {
            state.serialize_field("revises", revises)?;
        }
        if let Some(interpretation) = interpretation {
            state.serialize_field("interpretation", interpretation)?;
        }
        state.end()
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateProposedFields {
    id: String,
    commit: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    revises: Option<String>,
    #[serde(default)]
    interpretation: Option<Interpretation>,
}
impl<'de> Deserialize<'de> for CandidateProposed {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        let fields = CandidateProposedFields::deserialize(deserializer)?;
        let candidate = CandidateProposed {
            id: fields.id,
            commit: fields.commit,
            parent: fields.parent,
            revises: fields.revises,
        };
        Ok(candidate.carry_interpretation(fields.interpretation))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateMeasured {
    pub id: String,     pub metrics: Vec<Metric>,     pub gate: GateResult,     pub baseline_epoch: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_checks: Vec<FailedCheck>, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetSpent { pub seconds: f64, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateVerdict { pub id: String,     pub verdict: Verdict, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeChanged { pub scope: Scope, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalRefused { pub reason: String, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetroFailed { pub reason: String, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromoteBlocked { pub id: String,     pub reason: String, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewNotes { pub id: String,     pub reason: String, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerUsage { pub tokens_in: u64,     pub tokens_out: u64,     pub context: u64, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionCorrected { pub grounds: String,     pub request: String, }
impl Event { pub fn new(body: EventBody) -> Result<Self> { Self::with_generation(None, body) }
    pub fn with_generation(generation: Option<String>, body: EventBody) -> Result<Self> { Ok(Self {
            schema_version: EVENT_SCHEMA_VERSION,             event_id: Uuid::new_v4().to_string(),
            at: OffsetDateTime::now_utc().format(&Rfc3339)?,             generation,             body, }) } }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interpretation_round_trips_and_is_pub() {
        let interpretation = Interpretation {
            status: "present".into(),
            notes: vec!["note".into()],
            disclosure: Some(serde_json::json!({"schemaVersion": 1})),
        };
        let candidate = CandidateProposed {
            id: "cand-interp".into(),
            commit: "abc".into(),
            parent: None,
            revises: None,
        }.carry_interpretation(Some(interpretation.clone()));
        let text = serde_json::to_string(&candidate).unwrap();
        assert!(text.contains("\"interpretation\""));
        let restored: CandidateProposed = serde_json::from_str(&text).unwrap();
        assert_eq!(restored.interpretation.as_ref(), Some(&interpretation));
    }
    #[test]
    fn instruction_corrected_serializes_grounded_payload_keys() {
        let event = Event::new(EventBody::InstructionCorrected(InstructionCorrected {
            grounds: "上限が狭い".into(),
            request: "上限を 18 にしてよい".into(),
        }))
        .unwrap();
        let value: serde_json::Value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "instruction_corrected");
        assert_eq!(value["payload"]["grounds"], "上限が狭い");
        assert_eq!(value["payload"]["request"], "上限を 18 にしてよい");
    }

    #[test]
    fn candidate_proposed_without_interpretation_stays_backward_compatible() {
        let old = r#"{"id":"cand-old","commit":"abc","parent":null,"revises":null}"#;
        let candidate: CandidateProposed = serde_json::from_str(old).unwrap();
        assert!(candidate.interpretation.is_none());
        let text = serde_json::to_string(&candidate).unwrap();
        assert!(!text.contains("interpretation"));
        assert!(text.contains("\"id\":\"cand-old\""));
    }
}
