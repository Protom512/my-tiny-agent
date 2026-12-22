use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use harness_core::blob::BlobStore;
use harness_core::result::{GateResult, GateStatus};
use harness_core::{Error, Result};
use serde::Deserialize;
use uuid::Uuid;
use crate::cli::{parse_args, print_json, usage_error};
use crate::git;
use crate::measure::{self, BaselineMeasurement, BaselineOutcome};
use crate::operations;
use crate::oracle;
use crate::overview;
use crate::spec::{ProposerSpec, Spec};
use crate::worker;
const GATE_RESULT_FILE: &str = "start-gate-result.json";
struct Verification { base: f64,     measured: BaselineMeasurement,     gate: GateResult, }
#[derive(Deserialize)]
struct GateFile { gate: GateResult, }
pub fn command(args: &[String]) -> Result<ExitCode> {
    let parsed = match parse_args(args, &["--subject", "--request", "--out", "--agent", "--review-agent"], &["--approve", "--auto-promote", "--review-gate"]) {
        Ok(parsed) => parsed,         Err(message) => return Ok(usage_error(&message)),     };
    let subject = match parsed.value("--subject") { Some(subject) => PathBuf::from(subject),
        None => return Ok(usage_error("harness start needs --subject <repo>")), };
    let request_path = match parsed.value("--request") { Some(request) => PathBuf::from(request),
        None => return Ok(usage_error("harness start needs --request <file>")), };
    let out = match parsed.value("--out") {
        Some(out) => std::path::absolute(out).unwrap_or_else(|_| PathBuf::from(out)),
        None => return Ok(usage_error("harness start needs --out <dir>")), };
    let outcome = draft(&parsed, &subject, &request_path, &out);
    match &outcome {
        Err(error) => overview::record_start_failure(&out, &runner_reason(error)),
        Ok(_) => overview::clear_start_failure(&out),     }
    outcome }
fn runner_reason(error: &Error) -> String {
    match error { Error::Runner(reason) => reason.clone(), other => other.to_string() } }
fn draft(parsed: &crate::cli::Parsed, subject: &Path, request_path: &Path, out: &Path) -> Result<ExitCode> {
    let agent_path = parsed.value("--agent").map(PathBuf::from);
    let approve = parsed.given("--approve");
    let auto_promote = parsed.given("--auto-promote");
    let review_gate = parsed.given("--review-gate");
    let review_agent = parsed.value("--review-agent").map(PathBuf::from);
    let request = std::fs::read_to_string(request_path).map_err(|error| { Error::Runner(format!(
            "request file {} is missing (missing.txt, {error})", request_path.display() )) })?;
    let head = match git::head(&subject) { Ok(head) => head,         Err(_) => { return Err(Error::Runner(format!(
                "the subject {} is no git repository with commits; make an initial commit first", subject.display() )))
        } };
    match git::changes(&subject) { Ok(list) if !list.is_empty() => { return Err(Error::Runner(format!(
                "the subject has uncommitted or untracked files ({}); commit them, remove them or ignore them first, the draft is proved on a clean base",
                list.join(", ") ))) }
        Ok(_) => {}
        Err(error) => { return Err(Error::Runner(format!( "cannot inspect the subject for uncommitted changes: {error}"
            ))) } }
    if inside(&out, &subject) && !ignored(&subject, &out) { return Err(Error::Runner(format!(
            "the output directory {} lies inside the subject and is not ignored; pass --out outside the subject or ignore the directory",
            out.display() ))); }
    let reused = out.join("spec.json").is_file() && out.join("task.md").is_file();
    let mut agent_summary = serde_json::json!({ "reused": true });
    if !reused { let mut agent = load_agent(agent_path.as_deref())?;
        draft_env(&mut agent, &out)?;
        agent_summary = serde_json::json!({ "command": agent.command, "timeoutSec": agent.timeout_sec, });
        let prompt = prompt(&subject, &head, &out, &request)?;
        std::fs::create_dir_all(&out)
            .map_err(|error| Error::Runner(format!("cannot create {}: {error}", out.display())))?;
        std::fs::write(out.join("prompt.md"), prompt.as_bytes())
            .map_err(|error| Error::Runner(format!("cannot write prompt.md: {error}")))?;
        let run = worker::run(&agent, &out, prompt.as_bytes())?;
        if run.timed_out {
            return Err(Error::Runner(format!("the drafting agent timed out after {}s", agent.timeout_sec))); }
        if let Some(seconds) = run.silent { return Err(Error::Runner(format!(
            "the drafting agent was silent for {seconds}s and was killed by the hang watchdog"))); }
        if run.exit_code != Some(0) { let stderr = String::from_utf8_lossy(&run.stderr).trim().to_string();
            let code = run.exit_code.map_or_else(|| "killed without an exit code".to_string(), |code| code.to_string());
            return Err(Error::Runner(format!("the drafting agent exited with code {code}: {stderr}"))); }
        if let Ok(list) = git::changes(&subject) { if !list.is_empty() { return Err(Error::Runner(format!(
                    "the drafting agent edited the subject ({}); it may write only into the output directory",
                    list.join(", ") ))); } } }
    if !out.join("spec.json").is_file() { return Err(Error::Runner(format!(
        "the drafting agent wrote no spec.json in {}", out.display()))); }
    let (mut spec, _) = Spec::load(&out.join("spec.json"))
        .map_err(|error| Error::Runner(format!("cannot read the drafted spec.json: {error}")))?;
    let requested = spec.objective.reps;
    if !reused { spec.objective.reps = requested.max(3); }
    let proven = prove(&mut spec, &subject, &head, &out).map_err(Error::Runner)?;
    if !reused { write_reps(&out.join("spec.json"), spec.objective.reps)?; }
    record_auto_promote(&out, auto_promote, &subject)?;
    record_review_gate(&out, review_gate, review_agent.as_deref(), &spec)?;
    if approve {
        operations::init(&out.join("spec.json"), &out, &subject, Some((proven.measured, spec.objective.reps)))?;
    }
    let mut files: Vec<String> = std::fs::read_dir(&out)
        .map_err(|error| Error::Runner(format!("cannot list the output directory: {error}")))?
        .filter_map(|entry| entry.ok()) .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "prompt.md") .collect();
    files.sort();
    let scope = editable_scope(&spec);
    let needs = vec![
        format!("the measured base of {} is {}", spec.objective.metric, proven.base), format!(
            "the gate {} and refused mutant.patch",
            if proven.gate.status == GateStatus::Pass { "passed on the base" } else { "failed on the base" } ),
        "task.md carries the committing rule: Do not commit and do not stage".to_string(),
        format!("the editable scope of the draft: {scope:?}"), ];
    let report = serde_json::json!({ "lab": out.display().to_string(),
        "metric": { "name": spec.objective.metric, "baseValue": proven.base, "reps": requested },
        "gate": proven.gate, "files": files, "agent": agent_summary, "autoPromote": auto_promote,
        "reviewGate": review_gate, "needsApproval": needs, });
    print_json(&report)?;
    log::info!( "drafted {} for {} at {}; the base {} is {}; the gate passed on the base and refused mutant.patch{}",
        out.display(), subject.display(), head, spec.objective.metric, proven.base,
        if approve { "; the generation is open" } else { "" } );
    Ok(ExitCode::SUCCESS) }
fn draft_env(agent: &mut ProposerSpec, out: &Path) -> Result<()> {
    let scratch = out.join("scratch");
    std::fs::create_dir_all(&scratch)
        .map_err(|error| Error::Runner(format!("cannot create {}: {error}", scratch.display())))?;
    agent.env.insert("TMP".into(), scratch.to_string_lossy().into_owned());
    agent.env.insert("TEMP".into(), scratch.to_string_lossy().into_owned());
    let cargo_target = std::env::temp_dir().join("harness-draft-cargo-target");
    std::fs::create_dir_all(&cargo_target)
        .map_err(|error| Error::Runner(format!("cannot create {}: {error}", cargo_target.display())))?;
    agent.env.insert("CARGO_TARGET_DIR".into(), cargo_target.to_string_lossy().into_owned());
    agent.env.insert("CARGO_BUILD_TARGET_DIR".into(), cargo_target.to_string_lossy().into_owned());
    Ok(()) }
fn write_reps(path: &Path, reps: u32) -> Result<()> {
    let bytes = std::fs::read(path)
        .map_err(|error| Error::Runner(format!("cannot reread {}: {error}", path.display())))?;
    let mut document: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| Error::Runner(format!("cannot reread the drafted spec.json: {error}")))?;
    let current = document.get("objective").and_then(|objective| objective.get("reps"))
        .and_then(serde_json::Value::as_u64);
    if current == Some(u64::from(reps)) { return Ok(()); }
    let objective = document.get_mut("objective")
        .ok_or_else(|| Error::Runner("the drafted spec.json has no objective".into()))?;
    objective["reps"] = serde_json::json!(reps);
    let text = serde_json::to_string_pretty(&document)
        .map_err(|error| Error::Runner(format!("cannot restate the drafted spec.json: {error}")))?;
    std::fs::write(path, format!("{text}\n"))
        .map_err(|error| Error::Runner(format!("cannot rewrite {}: {error}", path.display())))?;
    Ok(()) }
fn load_agent(agent_path: Option<&Path>) -> Result<ProposerSpec> { let agent_path =
        agent_path.ok_or_else(|| Error::Runner("harness start needs --agent <agent.json>".into()))?;
    let bytes = std::fs::read(agent_path)
        .map_err(|error| Error::Runner(format!("cannot read the agent file {}: {error}", agent_path.display())))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| Error::Runner(format!("{} is not a proposer JSON: {error}", agent_path.display()))) }
fn prove(spec: &mut Spec, subject: &Path, head: &str, out: &Path) -> std::result::Result<Verification, String> {
    for env in [&mut spec.oracle.env, &mut spec.gate.env]
        .into_iter()
        .chain(spec.gate.checks.iter_mut().map(|check| &mut check.env)) { env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into()); }
    if spec.generation.base_commit != head { return Err(format!(
            "spec.json is drafted for commit {} but the subject is at {} (baseCommit)",
            spec.generation.base_commit, head )); }
    for (label, command) in [("oracle", &spec.oracle.command), ("gate", &spec.gate.command)] {
        if let Some(script) = stray_script(command, out) { return Err(format!(
                "the {label} command runs {} from outside the output directory {}",
                script.display(),                 out.display() )); } }
    for check in &spec.gate.checks {
        if let Some(script) = stray_script(&check.command, out) { return Err(format!(
                "the gate check {} runs {} from outside the output directory {}",
                check.name,                 script.display(),                 out.display() )); } }
    let task = std::fs::read_to_string(out.join("task.md"))
        .map_err(|error| format!("cannot read the drafted task.md: {error}"))?;
    let task = task.to_lowercase();
    if !(task.contains("do not commit") && task.contains("do not stage")) {
        return Err("task.md does not carry the committing rule (do not commit and do not stage)".into()); }
    let scope = editable_scope(spec);
    if !scope.is_empty() && !scope.iter().any(|dir| task.contains(&dir.replace('\\', "/").to_lowercase())) {
        return Err(format!("task.md does not name the editable scope {scope:?} (you may edit only)")); }
    let temp = std::env::temp_dir().join(format!("harness-start-{}", Uuid::new_v4().simple()));
    let proven = prove_at(spec, subject, head, out, &temp);
    let _ = std::fs::remove_dir_all(&temp);
    proven }
fn prove_at(spec: &mut Spec, subject: &Path, head: &str, out: &Path, temp: &Path) -> std::result::Result<Verification, String> {
    git::clone_at(subject, temp, head).map_err(|error| {
        format!("cannot check the subject out at {head} into a temporary directory: {error}") })?;
    let blobs = BlobStore::new(temp.join("blobs"));
    let measured = match measure::baseline(spec, temp, &blobs) { Ok(BaselineOutcome::Measured(measured)) => measured,
        Ok(BaselineOutcome::Crash { reason, evidence }) => {
            return Err(format!("the oracle crashed: {reason}; stderr: {}", measure::crash_tail(&blobs, &evidence))) }
        Ok(BaselineOutcome::Invalid { reason, .. }) => { return Err(format!("the oracle is invalid: {reason}")) }
        Err(error) => return Err(error.to_string()),     };
    let name = &spec.objective.metric;
    let metric = measured .metrics .iter() .find(|metric| &metric.name == name)
        .ok_or_else(|| format!("the oracle is invalid: {name} is missing from its output"))?;
    let range = measured.range.get(name).copied().unwrap_or(0.0);
    let spread = if metric.value.abs() <= f64::EPSILON { if range == 0.0 { 0.0 } else { f64::INFINITY } } else {
        range / metric.value.abs() };
    if spread > spec.objective.max_relative_spread { return Err(format!(
            "the oracle is invalid: the relative spread of {name} is {spread:.3}, above the limit {}; the base is not stable",
            spec.objective.max_relative_spread )); }
    let mut base_env = spec.gate.env.clone();
    base_env.insert("LAB_GATE_ON_BASE".to_string(), "1".to_string());
    let gate = gate_result(spec, temp, measured.oracle_result.as_deref(), &base_env)?;
    if gate.status != GateStatus::Pass {
        return Err(format!("the gate fails on the base: {}", gate.failures.join("; "))); }
    mutant_refused(spec, out, temp)?;
    Ok(Verification { base: metric.value, measured, gate }) }
fn gate_result(     spec: &Spec,     work: &Path,     oracle_result: Option<&[u8]>,     env: &std::collections::BTreeMap<String, String>, ) -> std::result::Result<GateResult, String> {
    let file = work.join(".git").join(GATE_RESULT_FILE);
    let entry = oracle::run_entry(&spec.gate.command, env, spec.oracle.network, spec.gate.timeout_sec, work, &file, oracle_result)
        .map_err(|error| format!("the gate crashed: {error}"))?;
    if entry.run.timed_out { return Err(format!("the gate timed out after {}s; stderr: {}",
            spec.gate.timeout_sec, measure::bytes_tail(&entry.run.stderr))); }
    if entry.run.exit_code != Some(0) { return Err(format!( "the gate exited with code {:?}: {}",
            entry.run.exit_code,             String::from_utf8_lossy(&entry.run.stderr).trim() )); }
    let bytes = entry .result .as_deref()
        .ok_or_else(|| "the gate wrote no result file to LAB_RESULT_FILE".to_string())?;
    let parsed: GateFile = serde_json::from_slice(bytes)
        .map_err(|error| format!("the gate result file is not a result JSON: {error}"))?;
    Ok(parsed.gate) }
fn mutant_refused(spec: &Spec, out: &Path, work: &Path) -> std::result::Result<(), String> {    let patch = std::env::current_dir().unwrap_or_default().join(out).join("mutant.patch");
    if !patch.is_file() { return Err(format!("the draft holds no {} for the gate to prove itself on", patch.display()));
    }
    let applied = crate::job::silent(&mut Command::new("git")) .arg("-C") .arg(work) .arg("apply") .arg("--whitespace=nowarn")
        .arg(&patch) .output() .map_err(|error| format!("{} could not be applied: {error}", patch.display()))?;
    if !applied.status.success() { let stderr = String::from_utf8_lossy(&applied.stderr).trim().to_string();
        return Err(format!("{} does not apply: {}", patch.display(), stderr)); }
    let gate = gate_result(spec, work, None, &spec.gate.env)?;
    if gate.status != GateStatus::Fail {
        return Err(format!("the gate accepts {}; a gate that passes a mutant proves nothing", patch.display())); }
    Ok(()) }
fn stray_script(command: &[String], out: &Path) -> Option<PathBuf> {
    command .iter() .skip(1) .map(|arg| out.join(arg)) .find(|path| path.is_file())
        .filter(|path| !canon(path).starts_with(&canon(out))) }
fn editable_scope(spec: &Spec) -> &[String] { if spec.generation.scope.current.is_empty() {
        &spec.generation.scope.universe } else { &spec.generation.scope.current } }
fn inside(path: &Path, root: &Path) -> bool { path.strip_prefix(root).is_ok() }
fn ignored(subject: &Path, out: &Path) -> bool { let path = out.to_string_lossy().replace('\\', "/");
    crate::job::silent(&mut Command::new("git")) .arg("-C") .arg(subject) .arg("check-ignore") .arg("--quiet") .arg(format!("{path}/"))
        .output() .map(|output| output.status.code() == Some(0)) .unwrap_or(false) }
fn canon(path: &Path) -> String { path.canonicalize().unwrap_or_else(|_| path.into()).display().to_string() }
fn record_auto_promote(out: &Path, enabled: bool, subject: &Path) -> Result<()> {
    let marker = out.join("auto-promote");
    if !enabled {
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()), }
        return Ok(()); }
    std::fs::write(&marker, format!("{}\n", canon(subject)))
        .map_err(|error| Error::Runner(format!("cannot write {}: {error}", marker.display())))?;
    Ok(()) }
fn record_review_gate(out: &Path, enabled: bool, agent: Option<&Path>, spec: &Spec) -> Result<()> {
    let marker = out.join("review-gate");
    if !enabled {
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()), }
        return Ok(()); }
    let reviewer = match agent {
        Some(agent) => { let bytes = std::fs::read(agent)
                .map_err(|error| Error::Runner(format!("cannot read the agent file {}: {error}", agent.display())))?;
            let reviewer: ProposerSpec = serde_json::from_slice(&bytes)
                .map_err(|error| Error::Runner(format!("{} is not a proposer JSON: {error}", agent.display())))?;
            reviewer.validate().map_err(|error| Error::Runner(format!("{} is not a usable reviewer: {error}", agent.display())))?;
            reviewer }
        None => spec.proposer()?.clone(), };
    let text = serde_json::to_string(&reviewer)
        .map_err(|error| Error::Runner(format!("cannot restate the reviewer JSON: {error}")))?;
    std::fs::write(&marker, format!("{text}\n"))
        .map_err(|error| Error::Runner(format!("cannot write {}: {error}", marker.display())))?;
    Ok(()) }

#[cfg(test)]
mod tests {
    use super::*;

    const ORACLE: &str = "@echo off\r\ncopy /Y result.json \"%LAB_RESULT_FILE%\" >nul\r\n";
    const GATE: &str = concat!(
        "@echo off\r\n",
        "if exist broken (\r\n",
        "  echo {\"schemaVersion\":1,\"gate\":{\"status\":\"fail\",\"failures\":[\"broken marker present\"]}} > \"%LAB_RESULT_FILE%\"\r\n",
        "  exit /b 0\r\n",
        ")\r\n",
        "echo {\"schemaVersion\":1,\"gate\":{\"status\":\"pass\",\"failures\":[]}} > \"%LAB_RESULT_FILE%\"\r\n",
        "exit /b 0\r\n"
    );

    fn draft_subject(root: &Path) -> String {
        let subject = root.join("subject");
        std::fs::create_dir_all(&subject).unwrap();
        git::run(&subject, &["init", "--quiet"]).unwrap();
        git::run(&subject, &["config", "user.email", "harness@example.invalid"]).unwrap();
        git::run(&subject, &["config", "user.name", "harness"]).unwrap();
        std::fs::write(subject.join("result.json"),
            r#"{"schemaVersion":1,"metrics":[{"name":"ms","value":100.0,"direction":"lower"}]}"#).unwrap();
        std::fs::write(subject.join("oracle.cmd"), ORACLE).unwrap();
        std::fs::write(subject.join("gate.cmd"), GATE).unwrap();
        std::fs::write(subject.join(".gitattributes"), "*.cmd text eol=crlf\n").unwrap();
        git::run(&subject, &["add", "."]).unwrap();
        git::run(&subject, &["commit", "--quiet", "-m", "base"]).unwrap();
        git::head(&subject).unwrap()
    }

    fn draft_lab(out: &Path, base: &str) {
        std::fs::create_dir_all(out).unwrap();
        let spec = serde_json::json!({
            "schemaVersion": 1,
            "generation": {
                "class": "tune",
                "baseCommit": base,
                "budget": { "maxIterations": 10, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
                "scope": { "universe": ["result.json", "broken"], "current": ["result.json"] }
            },
            "objective": { "metric": "ms", "direction": "lower", "reps": 3, "minEffect": 0.02,
                "maxRelativeSpread": 0.1 },
            "oracle": { "command": ["cmd", "/D", "/Q", "/C", "oracle.cmd"], "timeoutSec": 10,
                "network": "offline", "modelState": "unloaded" },
            "gate": { "command": ["cmd", "/D", "/Q", "/C", "gate.cmd"], "timeoutSec": 10 },
            "proposer": { "command": ["pi", "-p", "--no-session"], "timeoutSec": 900 }
        });
        std::fs::write(out.join("spec.json"), serde_json::to_vec_pretty(&spec).unwrap()).unwrap();
        std::fs::write(out.join("task.md"),
            "Make it fast.\n\nDo not commit and do not stage anything. You may edit only result.json.\n").unwrap();
        std::fs::write(out.join("mutant.patch"),
            "diff --git a/broken b/broken\nnew file mode 100644\n--- /dev/null\n+++ b/broken\n@@ -0,0 +1 @@\n+x\n").unwrap();
    }

    fn start_args(root: &Path, subject: &Path, out: &Path, flag: bool) -> Vec<String> {
        std::fs::write(root.join("request.txt"), "make the page faster\n").unwrap();
        let mut list = vec![
            "--subject".to_string(), subject.display().to_string(),
            "--request".to_string(), root.join("request.txt").display().to_string(),
            "--out".to_string(), out.display().to_string(), ];
        if flag { list.push("--auto-promote".to_string()); }
        list }

    #[test]
    fn auto_promote_flag_records_the_subject_for_the_runner() {
        let root = std::env::temp_dir().join(format!("harness-start-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let subject = root.join("subject");
        let base = draft_subject(&root);
        let out = root.join("out");
        draft_lab(&out, &base);

        let outcome = command(&start_args(&root, &subject, &out, true)).unwrap();
        assert_eq!(outcome, ExitCode::SUCCESS);
        let marker = out.join("auto-promote");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), format!("{}\n", canon(&subject)));

        let outcome = command(&start_args(&root, &subject, &out, false)).unwrap();
        assert_eq!(outcome, ExitCode::SUCCESS);
        assert!(!marker.exists());

        std::fs::remove_dir_all(&root).ok();
    }

    fn review_args(root: &Path, subject: &Path, out: &Path, gate: bool, agent: Option<&Path>) -> Vec<String> {
        std::fs::write(root.join("request.txt"), "make the page faster\n").unwrap();
        let mut list = vec![
            "--subject".to_string(), subject.display().to_string(),
            "--request".to_string(), root.join("request.txt").display().to_string(),
            "--out".to_string(), out.display().to_string(), ];
        if gate { list.push("--review-gate".to_string()); }
        if let Some(agent) = agent {
            list.push("--review-agent".to_string());
            list.push(agent.display().to_string()); }
        list }

    #[test]
    fn review_gate_flag_records_the_reviewer_for_the_runner() {
        let root = std::env::temp_dir().join(format!("harness-start-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let subject = root.join("subject");
        let base = draft_subject(&root);
        let out = root.join("out");
        draft_lab(&out, &base);

        let outcome = command(&review_args(&root, &subject, &out, true, None)).unwrap();
        assert_eq!(outcome, ExitCode::SUCCESS);
        let marker = out.join("review-gate");
        let reviewer: ProposerSpec = serde_json::from_str(&std::fs::read_to_string(&marker).unwrap()).unwrap();
        assert_eq!(reviewer.command, vec!["pi".to_string(), "-p".to_string(), "--no-session".to_string()]);

        let agent = root.join("reviewer.json");
        std::fs::write(&agent,
            br#"{"command":["cmd","/D","/Q","/C","reviewer.cmd"],"timeoutSec":30}"#).unwrap();
        let outcome = command(&review_args(&root, &subject, &out, true, Some(&agent))).unwrap();
        assert_eq!(outcome, ExitCode::SUCCESS);
        let reviewer: ProposerSpec = serde_json::from_str(&std::fs::read_to_string(&marker).unwrap()).unwrap();
        assert_eq!(reviewer.command,
            vec!["cmd".to_string(), "/D".to_string(), "/Q".to_string(), "/C".to_string(), "reviewer.cmd".to_string()]);
        assert_eq!(reviewer.timeout_sec, 30);

        let outcome = command(&review_args(&root, &subject, &out, false, None)).unwrap();
        assert_eq!(outcome, ExitCode::SUCCESS);
        assert!(!marker.exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn draft_env_points_cargo_target_dirs_outside_the_subject() {
        let root = std::env::temp_dir().join(format!("harness-start-cargo-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let subject = root.join("subject");
        std::fs::create_dir_all(&subject).unwrap();
        let out = root.join("out");
        let mut agent: ProposerSpec = serde_json::from_slice(b"{}").unwrap();
        draft_env(&mut agent, &out).unwrap();
        let cargo_target = std::env::temp_dir().join("harness-draft-cargo-target");
        let expected = cargo_target.to_string_lossy().into_owned();
        assert_eq!(agent.env.get("CARGO_TARGET_DIR").unwrap(), &expected);
        assert_eq!(agent.env.get("CARGO_BUILD_TARGET_DIR").unwrap(), &expected);
        assert!(cargo_target.is_dir());
        assert!(!inside(&cargo_target, &subject));
        assert!(!inside(&cargo_target, &out));
        assert_eq!(agent.env.get("TMP").unwrap(), &out.join("scratch").to_string_lossy().into_owned());
        assert_eq!(agent.env.get("TEMP").unwrap(), &out.join("scratch").to_string_lossy().into_owned());
        std::fs::remove_dir_all(&root).ok();
    }
}
fn prompt(subject: &Path, head: &str, out: &Path, request: &str) -> Result<String> { let mut prompt = format!(
        "You are a drafting agent. Write into your working directory {} the files \
         spec.json, task.md, oracle.py, gate.py, and mutant.patch.\n\n",
        out.display() );
    prompt.push_str(&format!("subject: {}\nhead: {head}\n\n", canon(subject)));
    prompt.push_str("Contract of the files:\n");
    prompt.push_str("- spec.json is a lab spec: {\"schemaVersion\": 1, \"generation\": {class, baseCommit, budget, scope}, \"objective\": {metric, direction, reps, minEffect, maxRelativeSpread}, \"oracle\": {command, timeoutSec, env, network}, \"gate\": {command, timeoutSec, env}, \"proposer\": {command, timeoutSec, env}}.\n");
    prompt.push_str("- oracle.py and gate.py run with the candidate checkout as their working directory and without network access, and each writes its result JSON to the file named in LAB_RESULT_FILE: the oracle {\"schemaVersion\": 1, \"metrics\": [{\"name\": \"...\", \"value\": 0.0, \"direction\": \"lower\"}]}, the gate {\"schemaVersion\": 1, \"gate\": {\"status\": \"pass\", \"failures\": []}} and exits 0. \"metrics\" must carry the objective metric; a missing metric, a wrong \"direction\", or a crash is refused by the harness; \"failures\" carry the reasons the working tree was refused.\n");
    prompt.push_str("- mutant.patch is a unified diff of a mutant the gate MUST refuse; the harness applies it with git apply and expects the gate to answer fail.\n");
    prompt.push_str("- the gate judges committed or working-tree changes only, and ignores untracked test artifacts (blobs/, target/, coverage output): test runs of the oracle must not be counted as changes.\n");
    prompt.push_str("- the harness runs the gate on the base checkout with no changes before any candidate (env LAB_GATE_ON_BASE=1 marks that run): the gate must pass when nothing is changed. Never fail the gate merely because the diff is empty or no in-scope file changed.\n");
    prompt.push_str("- task.md briefs the worker of the lab; it names the editable scope of the spec (for example: You may edit only: src) and carries the committing rule: Do not commit and do not stage. The harness commits for you. When the task adds workspace members or new dependencies, the scope must include Cargo.lock.\n\n");
    prompt.push_str("Rules: work only in the output directory; never touch the subject repository. Put all temporary work (scratch projects, probes, measurement scripts) into the scratch directory inside your output directory; the harness points TMP and TEMP there, and the guard refuses the draft if any file changes elsewhere in the subject, untracked files included.\n\n");
    prompt.push_str("The subject, at the head commit, checked out. Its tracked files:\n");
    for path in git::tracked(subject)? { prompt.push_str(&path);
        prompt.push('\n'); }
    prompt.push_str("\nThe request, word for word:\n");
    prompt.push_str(request);
    if !request.ends_with('\n') { prompt.push('\n'); }
    Ok(prompt) }
