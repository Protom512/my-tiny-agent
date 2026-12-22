use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};
use crate::result::{GateResult, Metric};
pub type GenerationId = String;
pub type CandidateId = String;
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub generations: BTreeMap<GenerationId, Generation>,     pub candidates: BTreeMap<CandidateId, Candidate>,
    pub current_generation: Option<GenerationId>,     pub frontier: Option<CandidateId>, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Generation { pub id: GenerationId,     pub status: GenerationStatus,     pub class: TransformClass,
    pub spec_hash: String,     pub oracle_hash: String,     pub gate_hash: String,
    pub base_commit: String,     pub baseline_epochs: Vec<BaselineEpoch>,     pub budget: Budget,
    pub scope: Scope,     pub close_reason: Option<CloseReason>,
    #[serde(default)]
    pub opened_at: String,     #[serde(default)]
    pub closed_at: Option<String>,     #[serde(default)]
    pub refusals: u32,     #[serde(default)]
    pub last_refusal: Option<String>,
    #[serde(default)]
    pub spent_seconds: f64,
    #[serde(default)]
    pub retro_failed: Option<String>, }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GenerationStatus { Open,     Closed, }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransformClass { Tune,     Optimize,     Explore, }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason { Budget,     Stalled,     Promoted,     Human,
    Target, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Budget {
    pub max_iterations: u32,     pub max_seconds: u64,     pub max_tokens: u64,     pub revision_cap: u32, }
impl Default for Budget { fn default() -> Self {
        Self { max_iterations: 100, max_seconds: 3600, max_tokens: 1_000_000, revision_cap: 2 } } }
impl State {    pub fn revision_depth(&self, id: &str) -> usize { let mut depth = 0;
        let mut current = self.candidates.get(id).and_then(|c| c.revises.clone());
        while let Some(revises) = current { depth += 1;
            current = self.candidates.get(&revises).and_then(|c| c.revises.clone()); }
        depth }
    pub fn candidates_of(&self, generation: &str) -> Vec<&Candidate> { let mut candidates: Vec<&Candidate> =
            self.candidates.values().filter(|c| c.generation == generation).collect();
        candidates.sort_by_key(|c| c.seq);
        candidates } }
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    #[serde(default)]
    pub universe: Vec<String>,     #[serde(default)]
    pub current: Vec<String>, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BaselineEpoch { pub epoch: u32,     pub reps: u32,     pub metrics: Vec<Metric>,
    pub mad: BTreeMap<String, f64>,     pub model_state: ModelState, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelState { Unloaded,     LoadedIdle,     LoadedFixed { profile: String }, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Candidate { pub id: CandidateId,     pub generation: GenerationId,     pub commit: String,
    pub parent: Option<CandidateId>,     pub revises: Option<CandidateId>,     pub status: CandidateStatus,
    pub metrics: Vec<Metric>,     pub gate: Option<GateResult>,     pub baseline_epoch: Option<u32>,
    #[serde(default)]
    pub seq: u32,
    #[serde(default)]
    pub failed_checks: Vec<FailedCheck>,
    #[serde(default)]
    pub review_notes: Option<String>, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FailedCheck { pub name: String,     pub reason: String, }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus { Proposed,     Measured,
    Revise,     Keep,     RejectMetric,     RejectGate,     RejectReview,     Crash,     Invalid,     Undiscriminated, }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict { Keep,     RejectMetric,     Revise,     RejectGate,     RejectReview,     Crash,     Invalid,     Undiscriminated, }
impl From<Verdict> for CandidateStatus { fn from(verdict: Verdict) -> Self { match verdict {
            Verdict::Keep => CandidateStatus::Keep,             Verdict::Revise => CandidateStatus::Revise,
            Verdict::RejectMetric => CandidateStatus::RejectMetric,
            Verdict::RejectGate => CandidateStatus::RejectGate,             Verdict::RejectReview => CandidateStatus::RejectReview,
            Verdict::Crash => CandidateStatus::Crash,
            Verdict::Invalid => CandidateStatus::Invalid,             Verdict::Undiscriminated => CandidateStatus::Undiscriminated,         } } }
