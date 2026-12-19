use serde::{Deserialize, Serialize};
pub const SCHEMA_VERSION: u32 = 1;
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OracleResult { pub schema_version: u32,     #[serde(default)]
    pub metrics: Vec<Metric>,     #[serde(default)]
    pub gate: GateResult,     #[serde(default)]
    pub timing: Timing,     #[serde(default)]
    pub artifacts: Vec<String>, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Metric { pub name: String,     pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,     pub direction: Direction, }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Direction { Lower,     Higher, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GateResult { pub status: GateStatus,     #[serde(default)]
    pub failures: Vec<String>,     #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<GateCheckResult>>, }
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GateCheckResult { pub name: String,     pub status: GateStatus,     #[serde(default)]
    pub failures: Vec<String>, }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GateStatus { Pass,     Fail, }
impl Default for GateResult { fn default() -> Self { Self { status: GateStatus::Pass, failures: Vec::new(), checks: None } } }
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Timing {
    #[serde(default)]
    pub wall_ms: Option<u64>, }
impl OracleResult { pub fn validate(&self) -> crate::Result<()> { if self.schema_version != SCHEMA_VERSION {
            return Err(crate::Error::Schema(format!( "unsupported result schemaVersion {} (expected {})",
                self.schema_version, SCHEMA_VERSION ))); }
        Ok(()) } }
