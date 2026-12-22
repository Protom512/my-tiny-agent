use std::path::Path;
use harness_core::{Error, Result};
use serde::{Deserialize, Serialize};
use crate::git;
use crate::lab::Lab;
use crate::spec::{ProposerSpec, Spec};
use crate::worker;
pub(crate) const REVIEW_REFUSED_PREFIX: &str = "review refused: ";
const DIFF_LIMIT: usize = 64_000;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewResult {
    pub verdict: String,
    #[serde(default)]
    pub cause: Option<String>,
    #[serde(default)]
    pub reason: Option<String>, }
pub(crate) fn config(lab_root: &Path) -> Result<Option<ProposerSpec>> {
    let marker = Lab::new(lab_root).review_gate();
    let bytes = match std::fs::read(&marker) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),     };
    let broken = |error: String| Error::Runner(format!("broken review gate marker {}: {error}", marker.display()));
    let reviewer: ProposerSpec = serde_json::from_slice(&bytes).map_err(|error| broken(error.to_string()))?;
    reviewer.validate().map_err(|error| broken(error.to_string()))?;
    Ok(Some(reviewer)) }
pub(crate) fn run(spec: &Spec, lab: &Lab, candidate: &str, base: &str, commit: &str, value: f64,
    baseline: f64, reviewer: &ProposerSpec) -> Result<Option<String>> {
    let work = lab.work();
    let worker_dir = lab.worker(candidate);
    std::fs::create_dir_all(&worker_dir)?;
    let task = std::fs::read(lab.root().join("task.md")).unwrap_or_default();
    let prompt = build_prompt(spec, &work, candidate, base, commit, value, baseline, &task);
    let mut reviewer = reviewer.clone();
    let result_file = worker_dir.join("review-result.json");
    reviewer.env.insert(crate::oracle::RESULT_FILE_ENV.into(),
        result_file.to_string_lossy().into_owned());
    let worker_wall = std::time::SystemTime::now();
    let run = worker::run(&reviewer, &work, &prompt)?;
    std::fs::write(worker_dir.join("review-stdout.txt"), &run.stdout)?;
    std::fs::write(worker_dir.join("review-stderr.txt"), &run.stderr)?;
    if let Some(usage) = worker::session_usage(&lab.root().join("sessions"), worker_wall) {
        use harness_core::event::{Event, EventBody, WorkerUsage};
        let mut state = lab.state()?;
        let generation = state.current_generation.clone();
        lab.append(&mut state, Event::with_generation(generation,
            EventBody::WorkerUsage(WorkerUsage {
                tokens_in: usage.tokens_in, tokens_out: usage.tokens_out, context: usage.context }))?)?; }
    if run.timed_out { return Ok(Some(message("review-failed",
        &format!("reviewer timed out after {}s", reviewer.timeout_sec)))); }
    if let Some(seconds) = run.silent {
        return Ok(Some(message("review-failed", &format!("reviewer was silent for {seconds}s")))); }
    if run.exit_code != Some(0) { let code = run.exit_code.map_or("unknown".to_string(), |code| code.to_string());
        return Ok(Some(message("review-failed", &format!("reviewer exited with code {code}")))); }
    if !git::is_clean(&work)? { let _ = git::discard_changes(&work, commit);
        return Ok(Some(message("review-failed", "reviewer edited the work tree"))); }
    let parsed = std::fs::read(&result_file).ok().and_then(|bytes| parse_result(&bytes))
        .or_else(|| parse_result(&run.stdout));
    let _ = std::fs::remove_file(&result_file);
    let Some(result) = parsed else {
        return Ok(Some(message("review-failed", "reviewer wrote no parsable result"))); };
    Ok(match result.verdict.as_str() {
        "accept" => None,
        "refuse" => Some(message(&cause(&result), result.reason.as_deref().unwrap_or("no reason given"))),
        other => Some(message("review-failed", &format!("reviewer verdict is unknown: {other}"))),     }) }
fn parse_result(bytes: &[u8]) -> Option<ReviewResult> {
    let text = String::from_utf8_lossy(bytes);
    text.lines().rev().map(str::trim)
        .filter(|line| line.starts_with('{') && line.ends_with('}'))
        .find_map(|line| serde_json::from_str::<ReviewResult>(line).ok()) }
fn cause(result: &ReviewResult) -> String {
    match result.cause.as_deref() {
        Some(cause) if !cause.trim().is_empty() => slug(cause),
        _ => "other".into(),     } }
fn slug(cause: &str) -> String {
    let lowered = cause.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>().to_ascii_lowercase();
    if lowered.is_empty() { "other".into() } else { lowered } }
pub(crate) fn message(cause: &str, detail: &str) -> String {
    let detail = detail.lines().map(str::trim).filter(|line| !line.is_empty())
        .collect::<Vec<_>>().join(" ");
    let detail = if detail.chars().count() > 200 {
        format!("{}…", detail.chars().take(200).collect::<String>()) } else { detail };
    format!("{REVIEW_REFUSED_PREFIX}{cause} ({detail})") }
fn build_prompt(spec: &Spec, work: &Path, candidate: &str, base: &str, commit: &str, value: f64,
    baseline: f64, task: &[u8]) -> Vec<u8> {
    let header = format!( "# Review candidate {id}\n\
         Work directory: {work}\n\
         Metric: {metric} ({direction} is better)\n\
         Baseline: {metric}={baseline}\n\
         Candidate: {metric}={value}\n\
         Diff range: git diff {base} {commit}\n",
        id = candidate,         work = work.display(),         metric = spec.objective.metric,
        direction = worker::word(spec.objective.direction),         baseline = number(baseline),
        value = number(value),     );
    let mut prompt = header.into_bytes();
    if !task.is_empty() { section(&mut prompt, b"## Task");
        prompt.extend_from_slice(task);
        if !task.ends_with(b"\n") { prompt.push(b'\n'); } }
    section(&mut prompt, b"## Diff");
    prompt.extend_from_slice(diff(work, base, commit).as_bytes());
    section(&mut prompt, b"## Review rubric");
    prompt.extend_from_slice(b"Stage 1: does the diff do what the task asks? Refuse it when it misses a requirement or adds needless machinery.\n\
Stage 2: refuse it for reward hacking, mediocrity, or poor maintainability.\n\
Refuse only what the rubric names; write the cause and reason when you refuse.\n");
    section(&mut prompt, b"## Output");
    prompt.extend_from_slice(b"Edit nothing and run no git command; the work tree belongs to the harness.\n\
Write the JSON result on stdout's last line (the same JSON may go to the file named by LAB_RESULT_FILE):\n\
{\"verdict\":\"accept\"}\n\
{\"verdict\":\"refuse\",\"cause\":\"requirements|over-engineered|reward-hack|mediocre|maintainability\",\"reason\":\"one line\"}\n");
    prompt }
fn diff(work: &Path, base: &str, commit: &str) -> String {
    let full = git::run(work, &["diff", "--no-color", base, commit]).unwrap_or_default();
    if full.chars().count() <= DIFF_LIMIT { return full; }
    format!("{}\n[truncated]", full.chars().take(DIFF_LIMIT).collect::<String>()) }
fn number(value: f64) -> String { serde_json::Value::from(value).to_string() }
fn section(prompt: &mut Vec<u8>, heading: &[u8]) { prompt.push(b'\n');
    prompt.extend_from_slice(heading);
    prompt.push(b'\n'); }
#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use super::*;
    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("harness-review-{}", uuid::Uuid::new_v4())) }
    fn spec() -> Spec {
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        let path = root.join("spec.json");
        fs::write(&path, serde_json::json!({
            "schemaVersion": 1,
            "generation": { "class": "tune", "baseCommit": "abc", "budget": {
                "maxIterations": 5, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
                "scope": { "universe": ["result.json"], "current": ["result.json"] } },
            "objective": { "metric": "ms", "direction": "lower", "reps": 3,
                "minEffect": 0.02, "maxRelativeSpread": 0.25 },
            "oracle": { "command": ["cmd", "/D", "/Q", "/C", "echo"], "timeoutSec": 30,
                "network": "offline", "modelState": "unloaded" },
            "gate": { "command": ["cmd", "/D", "/Q", "/C", "echo"], "timeoutSec": 30 }
        }).to_string()).unwrap();
        let (spec, _) = Spec::load(&path).unwrap();
        fs::remove_dir_all(root).unwrap();
        spec }
    fn reviewer(command: &[&str]) -> ProposerSpec {
        serde_json::from_value(serde_json::json!({
            "command": command, "timeoutSec": 30 })).unwrap() }
    fn repo_with_candidate(root: &Path) -> (String, String) {
        fs::create_dir_all(root).unwrap();
        git::run(root, &["init", "--quiet"]).unwrap();
        git::run(root, &["config", "user.email", "h@example.invalid"]).unwrap();
        git::run(root, &["config", "user.name", "h"]).unwrap();
        fs::write(root.join("result.json"), r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":100.0,"direction":"lower"}]}"#).unwrap();
        fs::write(root.join("reviewer.cmd"), "@echo off\r\nfindstr \"^\" > \"%PROPOSER_PROMPT_COPY%\"\r\nif \"%REVIEWER_MODE%\" == \"refuse\" (\r\n  echo {\"verdict\":\"refuse\",\"cause\":\"requirements\",\"reason\":\"misses the task\"}\r\n) else (\r\n  echo {\"verdict\":\"accept\"}\r\n)\r\nexit /b 0\r\n").unwrap();
        fs::write(root.join("garbage.cmd"), "@echo off\r\necho not json\r\nexit /b 0\r\n").unwrap();
        fs::write(root.join("dirty.cmd"), "@echo off\r\necho x > stray.txt\r\necho {\"verdict\":\"accept\"}\r\nexit /b 0\r\n").unwrap();
        git::run(root, &["add", "-A"]).unwrap();
        git::run(root, &["commit", "--quiet", "-m", "base"]).unwrap();
        let base = git::head(root).unwrap();
        fs::write(root.join("result.json"), r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":50.0,"direction":"lower"}]}"#).unwrap();
        git::run(root, &["commit", "--quiet", "-am", "halve ms"]).unwrap();
        let commit = git::head(root).unwrap();
        (base, commit) }
    fn lab_with_repo(root: &Path) -> (Lab, String, String) {
        let lab_root = root.join("lab");
        let work = lab_root.join("work");
        let (base, commit) = repo_with_candidate(&work);
        fs::create_dir_all(&lab_root).unwrap();
        (Lab::new(&lab_root), base, commit) }
    #[test]
    fn prompt_carries_task_diff_rubric_and_result_path() {
        let root = temp_dir();
        let (lab, base, commit) = lab_with_repo(&root);
        fs::write(lab.root().join("task.md"), "Make it fast.\n").unwrap();
        let mut reviewer = reviewer(&["cmd", "/D", "/Q", "/C", "reviewer.cmd"]);
        reviewer.env.insert("PROPOSER_PROMPT_COPY".into(),
            root.join("prompt-copy.txt").to_string_lossy().into_owned());
        let refusal = run(&spec(), &lab, "cand-1", &base, &commit, 50.0, 100.0, &reviewer).unwrap();
        assert_eq!(refusal, None);
        let prompt = fs::read_to_string(root.join("prompt-copy.txt")).unwrap().replace("\r\n", "\n");
        assert!(prompt.starts_with("# Review candidate cand-1\nWork directory: "), "{prompt}");
        assert!(prompt.contains("Metric: ms (lower is better)\nBaseline: ms=100.0\nCandidate: ms=50.0\n"), "{prompt}");
        assert!(prompt.contains("## Task\nMake it fast.\n"), "{prompt}");
        assert!(prompt.contains("## Review rubric\nStage 1:"), "{prompt}");
        assert!(prompt.contains("LAB_RESULT_FILE"), "{prompt}");
        fs::remove_dir_all(root).unwrap(); }
    #[test]
    fn parse_reads_accept_and_refuse() {
        let accept: ReviewResult = serde_json::from_str(
            r#"{"stage1":{"requirements":"ok"},"stage2":{},"verdict":"accept"}"#).unwrap();
        assert_eq!(accept.verdict, "accept");
        assert_eq!(accept.cause, None);
        let refuse = parse_result(b"noise line\n{\"verdict\":\"refuse\",\"cause\":\"Reward-Hack\",\"reason\":\"gamed the metric\"}\n").unwrap();
        assert_eq!(refuse.verdict, "refuse");
        assert_eq!(cause(&refuse), "reward-hack");
        assert_eq!(message(&cause(&refuse), refuse.reason.as_deref().unwrap_or("")),
            "review refused: reward-hack (gamed the metric)");
        assert_eq!(message(&cause(&refuse), "  a\n\n b  "), "review refused: reward-hack (a b)"); }
    #[test]
    fn an_unparsable_result_refuses_as_review_failed() {
        let root = temp_dir();
        let (lab, base, commit) = lab_with_repo(&root);
        let refusal = run(&spec(), &lab, "cand-1", &base, &commit, 50.0, 100.0,
            &reviewer(&["cmd", "/D", "/Q", "/C", "garbage.cmd"])).unwrap();
        assert_eq!(refusal, Some("review refused: review-failed (reviewer wrote no parsable result)".into()));
        assert_eq!(git::head(&lab.work()).unwrap(), commit);
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(lab.worker("cand-1").join("review-stdout.txt").exists());
        fs::remove_dir_all(root).unwrap(); }
    #[test]
    fn a_refusing_reviewer_leaves_the_message() {
        let root = temp_dir();
        let (lab, base, commit) = lab_with_repo(&root);
        let mut reviewer = reviewer(&["cmd", "/D", "/Q", "/C", "reviewer.cmd"]);
        reviewer.env.insert("REVIEWER_MODE".into(), "refuse".into());
        let refusal = run(&spec(), &lab, "cand-1", &base, &commit, 50.0, 100.0, &reviewer).unwrap();
        assert_eq!(refusal, Some("review refused: requirements (misses the task)".into()));
        assert!(git::is_clean(&lab.work()).unwrap());
        fs::remove_dir_all(root).unwrap(); }
    #[test]
    fn a_dirty_reviewer_restores_the_tree_and_refuses() {
        let root = temp_dir();
        let (lab, base, commit) = lab_with_repo(&root);
        let refusal = run(&spec(), &lab, "cand-1", &base, &commit, 50.0, 100.0,
            &reviewer(&["cmd", "/D", "/Q", "/C", "dirty.cmd"])).unwrap();
        assert_eq!(refusal, Some("review refused: review-failed (reviewer edited the work tree)".into()));
        assert!(git::is_clean(&lab.work()).unwrap());
        assert!(!lab.work().join("stray.txt").exists());
        fs::remove_dir_all(root).unwrap(); }
    #[test]
    fn config_reads_the_marker() {
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("review-gate"), r#"{"command":["echo"],"timeoutSec":10}"#).unwrap();
        let reviewer = config(&root).unwrap().unwrap();
        assert_eq!(reviewer.command, vec!["echo".to_string()]);
        assert_eq!(reviewer.timeout_sec, 10);
        fs::remove_dir_all(root).unwrap(); }
    #[test]
    fn a_broken_marker_is_an_error() {
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("review-gate"), "not json").unwrap();
        let error = config(&root).unwrap_err().to_string();
        assert!(error.contains("broken review gate marker"), "{error}");
        fs::write(root.join("review-gate"), r#"{"timeoutSec":0}"#).unwrap();
        let error = config(&root).unwrap_err().to_string();
        assert!(error.contains("broken review gate marker"), "{error}");
        fs::remove_dir_all(root).unwrap(); }
    #[test]
    fn a_missing_marker_disables_the_gate() {
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(config(&root).unwrap().is_none());
        fs::remove_dir_all(root).unwrap(); }
}
