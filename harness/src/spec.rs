//! The generation spec: what is measured, how, and the conditions that make it comparable.

use std::collections::BTreeMap;
use std::path::Path;

use harness_core::result::Direction;
use harness_core::state::{Budget, ModelState, Scope, TransformClass};
use serde::{Deserialize, Serialize};

pub const SPEC_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Spec {
    pub schema_version: u32,
    pub generation: GenerationSpec,
    pub objective: ObjectiveSpec,
    pub oracle: OracleSpec,
    pub gate: GateSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<AcceptanceSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationSpec {
    pub class: TransformClass,
    pub base_commit: String,
    pub budget: Budget,
    pub scope: Scope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectiveSpec {
    pub metric: String,
    pub direction: Direction,
    pub reps: u32,
    /// Relative improvement needed to keep, e.g. 0.02 for 2%.
    pub min_effect: f64,
    /// Relative spread above which the oracle is invalid, e.g. 0.10 for 10%.
    pub max_relative_spread: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OracleSpec {
    /// argv, executed without a shell. argv[0] is resolved through PATH.
    pub command: Vec<String>,
    pub timeout_sec: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub network: Network,
    #[serde(default)]
    pub model_state: ModelStateDefault,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateSpec {
    pub command: Vec<String>,
    pub timeout_sec: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceSpec {
    /// Hash of the frozen acceptance tests. Changing them starts a new generation.
    pub frozen_hash: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    #[default]
    Offline,
    /// Loopback-only proxy poisoning; no OS containment (harness-design.md 8.4).
    Open,
    /// OS-level outbound denial: dedicated sandbox user + Windows Firewall (WFP).
    Enforced,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelStateDefault {
    #[default]
    Unloaded,
    LoadedIdle,
    LoadedFixed,
}

impl Spec {
    /// Parse and validate a spec. The raw bytes are hashed as the generation's spec hash.
    pub fn load(path: &Path) -> harness_core::Result<(Self, String)> {
        let bytes = std::fs::read(path)?;
        let spec: Spec = serde_json::from_slice(&bytes)?;
        spec.validate()?;
        let digest = harness_core::hash::hash_bytes(&bytes);
        Ok((spec, digest))
    }

    pub fn validate(&self) -> harness_core::Result<()> {
        use harness_core::Error::Schema;
        if self.schema_version != SPEC_SCHEMA_VERSION {
            return Err(Schema(format!(
                "unsupported spec schemaVersion {} (expected {})",
                self.schema_version, SPEC_SCHEMA_VERSION
            )));
        }
        if self.generation.base_commit.is_empty() {
            return Err(Schema("generation.baseCommit is empty".into()));
        }
        if self.objective.metric.is_empty() {
            return Err(Schema("objective.metric is empty".into()));
        }
        if self.objective.reps == 0 {
            return Err(Schema("objective.reps must be positive".into()));
        }
        if !(0.0..1.0).contains(&self.objective.min_effect) {
            return Err(Schema("objective.minEffect must be in [0, 1)".into()));
        }
        if !(0.0..1.0).contains(&self.objective.max_relative_spread) {
            return Err(Schema(
                "objective.maxRelativeSpread must be in (0, 1)".into(),
            ));
        }
        if self.oracle.command.is_empty() {
            return Err(Schema("oracle.command is empty".into()));
        }
        if self.oracle.timeout_sec == 0 {
            return Err(Schema("oracle.timeoutSec must be positive".into()));
        }
        if self.gate.command.is_empty() {
            return Err(Schema("gate.command is empty".into()));
        }
        if self.gate.timeout_sec == 0 {
            return Err(Schema("gate.timeoutSec must be positive".into()));
        }
        for path in &self.generation.scope.current {
            if !self.generation.scope.universe.contains(path) {
                return Err(Schema(format!(
                    "scope.current {path} is outside scope.universe"
                )));
            }
        }
        Ok(())
    }

    /// The model state recorded in evidence. `loaded-fixed` has no profile here yet.
    pub fn model_state(&self) -> ModelState {
        match self.oracle.model_state {
            ModelStateDefault::Unloaded => ModelState::Unloaded,
            ModelStateDefault::LoadedIdle => ModelState::LoadedIdle,
            ModelStateDefault::LoadedFixed => ModelState::LoadedFixed {
                profile: "declared-in-spec".into(),
            },
        }
    }
}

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
    fn enforced_network_is_a_variant() {
        let mut value = raw();
        value["oracle"]["network"] = serde_json::json!("enforced");
        let spec: Spec = serde_json::from_value(value).unwrap();
        assert_eq!(spec.oracle.network, Network::Enforced);
        spec.validate().unwrap();
    }
}
