use std::collections::BTreeMap;
use std::path::Path;
use harness_core::result::Direction;
use harness_core::state::{Budget, ModelState, Scope, TransformClass};
use serde::{Deserialize, Serialize};
pub const SPEC_SCHEMA_VERSION: u32 = 1;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Spec { pub schema_version: u32,     pub generation: GenerationSpec,     pub objective: ObjectiveSpec,
    pub oracle: OracleSpec,     pub gate: GateSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<AcceptanceSpec>,
    #[serde(default, skip_serializing_if = "DiscriminationSpec::is_disabled")]
    pub discrimination: DiscriminationSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposer: Option<ProposerSpec>, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationSpec {
    pub class: TransformClass,     pub base_commit: String,     pub budget: Budget,     pub scope: Scope, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectiveSpec { pub metric: String,     pub direction: Direction,     pub reps: u32,
    pub min_effect: f64,    pub max_relative_spread: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<f64>, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OracleSpec {    pub command: Vec<String>,     pub timeout_sec: u64,     #[serde(default)]
    pub env: BTreeMap<String, String>,     #[serde(default)]
    pub network: Network,     #[serde(default)]
    pub model_state: ModelStateDefault, }
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiscriminationSpec {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_discrimination_max_files")]
    pub max_files: u32,
}
impl DiscriminationSpec { pub fn is_disabled(&self) -> bool { !self.enabled } }
fn default_discrimination_max_files() -> u32 { 6 }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateSpec { #[serde(default)] pub command: Vec<String>,     #[serde(default)] pub timeout_sec: u64,     #[serde(default)]
    pub env: BTreeMap<String, String>,     #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<GateCheckSpec>, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateCheckSpec { pub name: String,     pub command: Vec<String>,     pub timeout_sec: u64,     #[serde(default)]
    pub env: BTreeMap<String, String>, }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposerSpec {    #[serde(default = "default_proposer_command")]
    pub command: Vec<String>,    #[serde(default = "default_proposer_timeout")]
    pub timeout_sec: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hang_sec: Option<u64>,    #[serde(default)]
    pub env: BTreeMap<String, String>, }
fn default_proposer_command() -> Vec<String> {
    ["pi", "-p", "--no-session"].iter().map(|part| part.to_string()).collect() }
fn default_proposer_timeout() -> u64 { 900 }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceSpec {    pub frozen_hash: String, }
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    #[default]
    Offline,    Open,    Enforced, }
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelStateDefault {
    #[default]
    Unloaded,     LoadedIdle,     LoadedFixed, }
impl ProposerSpec { pub(crate) fn validate(&self) -> harness_core::Result<()> { use harness_core::Error::Schema;
        if self.command.is_empty() { return Err(Schema("proposer.command is empty".into())); }
        if self.timeout_sec == 0 { return Err(Schema("proposer.timeoutSec must be positive".into())); }
        Ok(()) } }
impl Spec {    pub fn load(path: &Path) -> harness_core::Result<(Self, String)> { let bytes = std::fs::read(path)?;
        let spec: Spec = serde_json::from_slice(&bytes)?;
        spec.validate()?;
        let digest = harness_core::hash::hash_bytes(&bytes);
        Ok((spec, digest)) }
    pub fn validate(&self) -> harness_core::Result<()> { use harness_core::Error::Schema;
        if self.schema_version != SPEC_SCHEMA_VERSION { return Err(Schema(format!(
                "unsupported spec schemaVersion {} (expected {})", self.schema_version, SPEC_SCHEMA_VERSION ))); }
        if self.generation.base_commit.is_empty() { return Err(Schema("generation.baseCommit is empty".into())); }
        if self.objective.metric.is_empty() { return Err(Schema("objective.metric is empty".into())); }
        if self.objective.reps == 0 { return Err(Schema("objective.reps must be positive".into())); }
        if !(0.0..1.0).contains(&self.objective.min_effect) {
            return Err(Schema("objective.minEffect must be in [0, 1)".into())); }
        if !(0.0..1.0).contains(&self.objective.max_relative_spread) {
            return Err(Schema("objective.maxRelativeSpread must be in (0, 1)".into())); }
        if self.oracle.command.is_empty() { return Err(Schema("oracle.command is empty".into())); }
        if self.oracle.timeout_sec == 0 { return Err(Schema("oracle.timeoutSec must be positive".into())); }
        if self.gate.checks.is_empty() {
            if self.gate.command.is_empty() { return Err(Schema("gate.command is empty".into())); }
            if self.gate.timeout_sec == 0 { return Err(Schema("gate.timeoutSec must be positive".into())); }
        } else {
            let mut seen: Vec<&str> = Vec::new();
            for check in &self.gate.checks {
                if check.name.trim().is_empty() { return Err(Schema("gate.checks[].name is empty".into())); }
                if check.command.is_empty() { return Err(Schema(format!("gate check {} has no command", check.name))); }
                if check.timeout_sec == 0 { return Err(Schema(format!("gate check {} needs a positive timeoutSec", check.name))); }
                if seen.contains(&check.name.as_str()) { return Err(Schema(format!("gate check {} is duplicated", check.name))); }
                seen.push(&check.name); } }
        if self.proposer.as_ref().is_some_and(|proposer| proposer.hang_sec == Some(0)) {
            return Err(Schema("proposer.hangSec must be positive".into())); }
        for path in &self.generation.scope.current { if !self.generation.scope.universe.contains(path) {
                return Err(Schema(format!("scope.current {path} is outside scope.universe"))); } }
        Ok(()) }
    pub fn proposer(&self) -> harness_core::Result<&ProposerSpec> { let proposer = self .proposer .as_ref()
            .ok_or_else(|| harness_core::Error::Schema("spec has no proposer block".into()))?;
        proposer.validate()?;
        Ok(proposer) }
    pub fn model_state(&self) -> ModelState { match self.oracle.model_state {
            ModelStateDefault::Unloaded => ModelState::Unloaded,
            ModelStateDefault::LoadedIdle => ModelState::LoadedIdle,
            ModelStateDefault::LoadedFixed => ModelState::LoadedFixed { profile: "declared-in-spec".into() }, } } }
#[cfg(test)]
mod tests {
    use super::*;

    fn raw() -> serde_json::Value {
        serde_json::json!({
            "schemaVersion": 1,
            "generation": {
                "class": "tune",
                "baseCommit": "abc",
                "budget": {
                    "maxIterations": 10,
                    "maxSeconds": 60,
                    "maxTokens": 1000,
                    "revisionCap": 2
                },
                "scope": { "universe": ["src"], "current": ["src"] }
            },
            "objective": {
                "metric": "ms",
                "direction": "lower",
                "reps": 5,
                "minEffect": 0.02,
                "maxRelativeSpread": 0.1
            },
            "oracle": {
                "command": ["python", "bench.py"],
                "timeoutSec": 30,
                "network": "offline",
                "modelState": "unloaded"
            },
            "gate": { "command": ["python", "gate.py"], "timeoutSec": 30 }
        })
    }

    fn spec() -> Spec {
        serde_json::from_value(raw()).unwrap()
    }

    #[test]
    fn minimal_spec_is_valid() {
        spec().validate().unwrap();
    }

    #[test]
    fn scope_escape_is_rejected() {
        let mut value = raw();
        value["generation"]["scope"]["current"] = serde_json::json!(["other"]);
        let spec: Spec = serde_json::from_value(value).unwrap();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn proposer_block_is_optional_and_defaults() {
        assert!(spec().proposer.is_none());
        assert_eq!(spec().proposer().unwrap_err().to_string(), "schema: spec has no proposer block");
        let mut value = raw();
        value["proposer"] = serde_json::json!({});
        let spec: Spec = serde_json::from_value(value).unwrap();
        let proposer = spec.proposer().unwrap();
        assert_eq!(proposer.command, ["pi", "-p", "--no-session"]);
        assert_eq!((proposer.timeout_sec, proposer.env.clone()), (900, BTreeMap::new()));
        let mut value = raw();
        value["proposer"] = serde_json::json!({ "command": [], "timeoutSec": 0 });
        let spec: Spec = serde_json::from_value(value).unwrap();
        spec.validate().unwrap();
    }

    #[test]
    fn proposer_block_refuses_with_one_message() {
        let mut value = raw();
        value["proposer"] = serde_json::json!({ "command": [] });
        let spec: Spec = serde_json::from_value(value).unwrap();
        assert_eq!(spec.proposer().unwrap_err().to_string(), "schema: proposer.command is empty");
        let mut value = raw();
        value["proposer"] = serde_json::json!({ "command": ["worker"], "timeoutSec": 0 });
        let spec: Spec = serde_json::from_value(value).unwrap();
        assert_eq!(spec.proposer().unwrap_err().to_string(), "schema: proposer.timeoutSec must be positive");
    }

    #[test]
    fn enforced_network_is_a_variant() {
        let mut value = raw();
        value["oracle"]["network"] = serde_json::json!("enforced");
        let spec: Spec = serde_json::from_value(value).unwrap();
        assert_eq!(spec.oracle.network, Network::Enforced);
        spec.validate().unwrap();
    }
}
