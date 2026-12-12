//! Judgment over repeated measurements: medians, spread validity, and verdicts.
use crate::result::{Direction, GateResult, GateStatus};
use crate::state::Verdict;
pub const DEFAULT_REPS: u32 = 5;
pub const DEFAULT_MIN_EFFECT: f64 = 0.02;
pub const DEFAULT_MAX_RELATIVE_SPREAD: f64 = 0.10;
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Judgment { pub reps: u32,     pub min_effect: f64,     pub max_relative_spread: f64,
    /// The objective's target: reaching it keeps a candidate whatever the improvement is.
    pub target: Option<f64>, }
impl Default for Judgment { fn default() -> Self { Self {
            reps: DEFAULT_REPS,             min_effect: DEFAULT_MIN_EFFECT,
            max_relative_spread: DEFAULT_MAX_RELATIVE_SPREAD,             target: None,         } } }
/// The improvement a keep needs over a baseline of `median` and `mad` (harness-design.md 7).
pub fn keep_threshold(median: f64, mad: f64, min_effect: f64) -> f64 {
    (min_effect * median.abs()).max(3.0 * mad) }
fn reaches(value: f64, target: f64, direction: Direction) -> bool { match direction {
        Direction::Lower => value <= target, Direction::Higher => value >= target, } }
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BaselineStats { pub median: f64,     pub mad: f64, }
impl BaselineStats { /// Median and median absolute deviation of one metric's baseline repetitions.
    pub fn from_reps(reps: &[f64]) -> Option<Self> { let median = median(reps)?;
        Some(Self { median, mad: median_absolute_deviation(reps, median) }) }
    /// Relative spread (MAD / |median|). A median near zero must have zero MAD.
    pub fn relative_spread(&self) -> f64 { if self.median.abs() <= f64::EPSILON { if self.mad == 0.0 { 0.0 } else {
                f64::INFINITY } } else { self.mad / self.median.abs() } }
    pub fn is_valid(&self, judgment: Judgment) -> bool { self.relative_spread() <= judgment.max_relative_spread } }
pub fn median(values: &[f64]) -> Option<f64> { if values.is_empty() { return None; }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    Some(if sorted.len() % 2 == 0 { (sorted[mid - 1] + sorted[mid]) / 2.0 } else { sorted[mid] }) }
pub fn median_absolute_deviation(values: &[f64], center: f64) -> f64 {
    let deviations: Vec<f64> = values.iter().map(|v| (v - center).abs()).collect();
    median(&deviations).unwrap_or(0.0) }
/// Improvement of `candidate` over `baseline` in metric units.
/// Follows the metric's declared direction.
pub fn improvement(baseline: BaselineStats, candidate: f64, direction: Direction) -> f64 { match direction {
        Direction::Lower => baseline.median - candidate, Direction::Higher => candidate - baseline.median,     } }
/// A keep needs the objective improvement above `max(min_effect * |median|, 3 * MAD)`, or the
/// candidate at the objective's target. Gate failure takes precedence over metric rejection. An
/// invalid baseline cannot decide.
pub fn decide(     baseline: BaselineStats,     candidate: f64,     direction: Direction,
    gate: &GateResult,     judgment: Judgment, ) -> Verdict { if !baseline.is_valid(judgment) { return Verdict::Invalid;
    }
    if gate.status == GateStatus::Fail { return Verdict::RejectGate; }
    let threshold = keep_threshold(baseline.median, baseline.mad, judgment.min_effect);
    if improvement(baseline, candidate, direction) > threshold { return Verdict::Keep; }
    if judgment.target.is_some_and(|target| reaches(candidate, target, direction)) { return Verdict::Keep; }
    Verdict::RejectMetric }
#[cfg(test)]
mod tests {
    use super::*;

    fn stats(values: &[f64]) -> BaselineStats {
        BaselineStats::from_reps(values).unwrap()
    }

    #[test]
    fn median_handles_odd_and_even_counts() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn mad_is_median_absolute_deviation() {
        let s = stats(&[10.0, 10.0, 12.0]);
        assert_eq!(s.median, 10.0);
        assert_eq!(s.mad, 0.0);
        let s = stats(&[10.0, 11.0, 14.0]);
        assert_eq!(s.median, 11.0);
        assert_eq!(s.mad, 1.0);
    }

    #[test]
    fn spread_threshold_marks_noisy_oracles_invalid() {
        let quiet = stats(&[100.0, 100.0, 100.0]);
        assert!(quiet.is_valid(Judgment::default()));
        let noisy = stats(&[100.0, 115.0, 130.0]);
        assert!(!noisy.is_valid(Judgment::default()));
    }

    #[test]
    fn near_zero_median_needs_zero_mad() {
        let stable = stats(&[0.0, 0.0, 0.0]);
        assert_eq!(stable.relative_spread(), 0.0);
        let noisy = stats(&[-1.0, 0.0, 2.0]);
        assert_eq!(noisy.relative_spread(), f64::INFINITY);
    }

    #[test]
    fn keep_requires_min_effect() {
        let baseline = stats(&[100.0; 5]);
        let gate = GateResult { status: GateStatus::Pass, failures: vec![] };
        assert_eq!(
            decide(baseline, 98.0, Direction::Lower, &gate, Judgment::default()),
            Verdict::RejectMetric
        );
        assert_eq!(decide(baseline, 97.0, Direction::Lower, &gate, Judgment::default()), Verdict::Keep);
    }

    #[test]
    fn reaching_the_target_is_kept_whatever_the_min_effect() {
        let baseline = stats(&[100.0; 1]);
        let gate = GateResult { status: GateStatus::Pass, failures: vec![] };
        let judgment = Judgment { target: Some(98.0), ..Judgment::default() };
        assert_eq!(decide(baseline, 98.0, Direction::Lower, &gate, judgment), Verdict::Keep);
        let judgment = Judgment { target: Some(97.5), ..Judgment::default() };
        assert_eq!(decide(baseline, 98.0, Direction::Lower, &gate, judgment), Verdict::RejectMetric);
    }

    #[test]
    fn gate_failure_wins_over_improvement() {
        let baseline = stats(&[100.0; 5]);
        let gate = GateResult { status: GateStatus::Fail, failures: vec!["golden".into()] };
        assert_eq!(decide(baseline, 10.0, Direction::Lower, &gate, Judgment::default()), Verdict::RejectGate);
    }

    #[test]
    fn higher_direction_inverts_the_delta() {
        let baseline = stats(&[100.0; 5]);
        let gate = GateResult { status: GateStatus::Pass, failures: vec![] };
        assert_eq!(decide(baseline, 103.0, Direction::Higher, &gate, Judgment::default()), Verdict::Keep);
        assert_eq!(
            decide(baseline, 97.0, Direction::Higher, &gate, Judgment::default()),
            Verdict::RejectMetric
        );
    }
}
