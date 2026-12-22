use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};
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
    PromoteBlocked(PromoteBlocked),     ReviewNotes(ReviewNotes), }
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
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateProposed { pub id: String,     pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revises: Option<String>, }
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
impl Event { pub fn new(body: EventBody) -> Result<Self> { Self::with_generation(None, body) }
    pub fn with_generation(generation: Option<String>, body: EventBody) -> Result<Self> { Ok(Self {
            schema_version: EVENT_SCHEMA_VERSION,             event_id: Uuid::new_v4().to_string(),
            at: OffsetDateTime::now_utc().format(&Rfc3339)?,             generation,             body, }) } }
