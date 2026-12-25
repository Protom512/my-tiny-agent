use std::path::{Path, PathBuf};
use std::process::ExitCode;
use time::OffsetDateTime;
use crate::measure::{self, Outcome};
use crate::operations;
use crate::overview;
use crate::report;
use crate::rules::LoopStop;
use crate::sandbox;
use crate::spec::Spec;
use harness_core::{blob::BlobStore, Error, Result as HResult};
const USAGE: &str = "usage: harness <command> [options]
commands a person needs:
  setup
        make the sandbox user and its offline firewall rule ready
  start --subject <repo> --request <file> --out <dir> [--agent <agent.json>] [--approve] [--auto-promote] [--review-gate] [--review-agent <agent.json>]
        draft a lab for the request and prove the draft on the subject; --auto-promote
        lets the runner land every keep on the subject by itself; --review-gate
        writes the reviewer into <lab>/review-gate (--review-agent picks the
        reviewer JSON, otherwise the drafting agent reviews the keeps)
  run <lab> [--runs N] [--wait S] [--task <file>]
        propose candidates until a stop rule applies; when <lab>/review-gate
        is present, every keep is also judged by that reviewer
  status [<lab>] [--parent <dir>] [--json]
        with a lab: print the state of the lab as one JSON object;
        with no lab: list every lab under <parent>/.harness/labs (the current
        directory by default) as one line per lab, naming the dead ones and why;
        --json prints the same list as a JSON array
  retro <lab> [--generation <id>]
        aggregate the last closed generation into retro.md and print the same JSON;
        retro.md is also written when a generation closes
  tui [labs_parent_dir]
        show the lab table and the selected lab's candidates in the terminal;
        up/down select a lab, tab toggles candidates/events, r reloads,
        p promotes the selected lab's pending keep onto the subject, q quits
  prune <labs_parent_dir> [--older-than DAYS] [--dry-run]
        delete the archives of closed generations older than DAYS (default 14) under
        <labs_parent>/.harness/labs; --dry-run only reports what it would delete
Every lab command takes the lab as its first argument and reads the spec from the lab:
init, baseline, evaluate, propose, revise, promote, close, correct, measure.
Hidden commands kept for scripts: sandbox <setup|teardown|status|exec>.
A lab holds its spec, its events, and its work. Development follows one generation:
start opens it, run proposes candidates into it, close archives it.";
#[derive(Default)]
pub struct Parsed { pub positionals: Vec<String>,     values: Vec<(String, String)>,     flags: Vec<String>, }
impl Parsed { pub fn value(&self, name: &str) -> Option<&str> {
        self.values.iter().find(|(option, _)| option == name).map(|(_, value)| value.as_str()) }
    pub fn given(&self, name: &str) -> bool { self.flags.iter().any(|flag| flag == name) } }
pub fn parse_args(args: &[String], values: &[&str], flags: &[&str]) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut index = 0;
    while index < args.len() { let arg = &args[index];
        if arg.starts_with("--") { if flags.contains(&arg.as_str()) { parsed.flags.push(arg.clone());
                index += 1; } else if values.contains(&arg.as_str()) {
                let value = args.get(index + 1).ok_or_else(|| format!("missing value for {arg}"))?;
                parsed.values.push((arg.clone(), value.clone()));
                index += 2; } else { return Err(format!("{arg} is not an option of this command")); } } else {
            parsed.positionals.push(arg.clone());
            index += 1; } }
    Ok(parsed) }
fn count(parsed: &Parsed, name: &str, minimum: u64) -> Result<Option<u64>, String> {
    match parsed.value(name).map(|value| value.parse::<u64>()) { Some(Ok(count)) if count >= minimum => Ok(Some(count)),
        Some(_) => Err(format!("{name} needs a whole number of {minimum} or more")), None => Ok(None),     } }
fn one_positional(parsed: &Parsed, lab: &str, command: &str) -> Result<String, ExitCode> {
    if parsed.positionals.len() == 1 { return Ok(lab.to_string()); }
    match parsed.positionals.get(1) {
        Some(extra) => Err(usage_error(&format!(
            "harness {command} takes one lab; {extra} is an extra argument"))),
        None => Err(usage_error(&format!("usage: harness {command} <lab>"))),     } }
fn lab_of(lab: &str) -> Result<(), Error> {
    if Path::new(lab).join("spec.json").is_file() { Ok(()) } else {
        Err(Error::Runner(format!("{lab} is not a lab: it holds no spec.json"))) } }
pub(crate) fn usage_error(message: &str) -> ExitCode { log::error!("harness: {message}");
    ExitCode::from(2) }
fn lab_command(     args: &[String],     command: &str,     values: &[&str],     flags: &[&str],
) -> Result<(Parsed, String), ExitCode> {
    let parsed = parse_args(args, values, flags).map_err(|message| usage_error(&message))?;
    let lab = parsed .positionals .first() .cloned()
        .ok_or_else(|| usage_error(&format!("usage: harness {command} <lab>")))?;
    Ok((parsed, lab)) }
macro_rules! lab { ($args:expr, $name:expr, $values:expr, $flags:expr) => {
        match lab_command($args, $name, $values, $flags) {
            Ok(both) => both,             Err(code) => return Ok(code),         } }; }
fn spec_of(lab: &str) -> PathBuf { Path::new(lab).join("spec.json") }
fn auto_promote_subject(lab: &str) -> Option<PathBuf> {
    std::fs::read_to_string(crate::lab::Lab::new(lab).auto_promote()).ok()
        .map(|text| text.trim().to_string()).filter(|text| !text.is_empty()).map(PathBuf::from) }
fn task_of(parsed: &Parsed, lab: &str) -> Result<PathBuf, String> { match parsed.value("--task") {
        Some(task) => Ok(PathBuf::from(task)),         None => { let fallback = Path::new(lab).join("task.md");
            if fallback.is_file() { Ok(fallback) } else {
                Err("no --task <file> was given and the lab holds no task.md; pass --task or write task.md into the lab".into())
            } } } }
pub fn print_json(value: &impl serde::Serialize) -> HResult<()> { println!("{}", serde_json::to_string_pretty(value)?);
    Ok(()) }
pub fn help_command() -> HResult<ExitCode> { println!("{USAGE}");
    Ok(ExitCode::SUCCESS) }
pub fn usage_command() -> HResult<ExitCode> { eprintln!("{USAGE}");
    Ok(ExitCode::from(2)) }
pub fn setup_command(_args: &[String]) -> HResult<ExitCode> { sandbox::ensure()?;
    let state = sandbox::status_json()?;
    let network = sandbox::network_state();
    print_json(&serde_json::json!({
        "user": state["user"], "network": network, "credentialFile": state["credentialFile"],
        "firewallRule": state["firewallRule"], "elevated": state["elevated"], }))?;
    log::info!( "sandbox user {} is ready; outbound traffic is {}", state["user"].as_str().unwrap_or(""), network );
    Ok(ExitCode::SUCCESS) }
pub fn init_command(args: &[String]) -> HResult<ExitCode> {
    let usage = "harness init <spec.json> <lab> --subject <repo>";
    let parsed = match parse_args(args, &["--subject"], &[]) {
        Ok(parsed) => parsed,         Err(message) => return Ok(usage_error(&message)),     };
    let (spec, lab) = match (parsed.positionals.first(), parsed.positionals.get(1)) {
        (Some(spec), Some(lab)) => (spec.clone(), lab.clone()),         _ => return Ok(usage_error(usage)), };
    let subject = match parsed.value("--subject") {
        Some(subject) => subject.to_string(),         None => return Ok(usage_error(usage)),     };
    let opened = operations::init(Path::new(&spec), Path::new(&lab), Path::new(&subject), None)?;
    report::write_state(Path::new(&lab))?;
    print_json(&serde_json::json!({ "generation": opened.generation, "base": opened.base, }))?;
    Ok(ExitCode::SUCCESS) }
pub fn baseline_command(args: &[String]) -> HResult<ExitCode> { let (_parsed, lab) = lab!(args, "baseline", &[], &[]);
    let epoch = operations::baseline(&spec_of(&lab), Path::new(&lab))?;
    report::write_state(Path::new(&lab))?;
    print_json(&serde_json::json!({ "epoch": epoch }))?;
    Ok(ExitCode::SUCCESS) }
pub fn evaluate_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "evaluate", &["--commit"], &[]);
    let commit = parsed.value("--commit").map(str::to_string).or_else(|| parsed.positionals.get(1).cloned());
    let evaluation = operations::evaluate(&spec_of(&lab), Path::new(&lab), commit.as_deref())?;
    report::write_state(Path::new(&lab))?;
    operations::flush_narration();
    print_json(&evaluation_json(&evaluation))?;
    Ok(ExitCode::SUCCESS) }
pub fn propose_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "propose", &["--task"], &[]);
    let _run_lock = run_lock(&lab)?;
    let task = parsed.value("--task").map(PathBuf::from);
    let proposal = match operations::propose(&spec_of(&lab), Path::new(&lab), task.as_deref()) {
        Ok(proposal) => proposal,
        Err(operations::ProposeError::Refused(message)) => {
            log::error!("harness: {message}");
            let _ = report::write_state(Path::new(&lab));
            return Ok(ExitCode::FAILURE);
        }
        Err(operations::ProposeError::Closed(reason)) => {
            log::warn!("harness: the generation was closed ({}); open a new one", crate::worker::word(reason));
            let _ = report::write_state(Path::new(&lab));
            return Ok(ExitCode::FAILURE);
        }
        Err(operations::ProposeError::Other(error)) => return Err(error),
    };
    report::write_state(Path::new(&lab))?;
    operations::flush_narration();
    print_json(&operations::proposal_json(&proposal))?;
    Ok(ExitCode::SUCCESS) }
pub fn run_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "run", &["--runs", "--wait", "--task"], &[]);
    let (runs, wait) = match (count(&parsed, "--runs", 1), count(&parsed, "--wait", 0)) {
        (Ok(runs), Ok(wait)) => (runs, wait),
        (Err(message), _) | (_, Err(message)) => return Ok(usage_error(&message)),     };
    let lab = match one_positional(&parsed, &lab, "run") { Ok(lab) => lab, Err(code) => return Ok(code) };
    let task = task_of(&parsed, &lab).map_err(Error::Runner)?;
    lab_of(&lab)?;
    let _run_lock = run_lock(&lab)?;
    let _alive = operations::run_guard(Path::new(&lab))?;
    let auto_promote = auto_promote_subject(&lab);
    let outcome = operations::loop_propose(         &spec_of(&lab),         Path::new(&lab),         &task,
        runs.map(|count| count as usize),         wait.unwrap_or(0),         auto_promote.as_deref(),     )?;
    let stopped = match outcome.stopped { LoopStop::Closed => "closed", LoopStop::Budget => "budget",
        LoopStop::Runs => "runs", };
    report::write_state(Path::new(&lab))?;
    operations::flush_narration();
    print_json(&serde_json::json!({ "generation": outcome.generation, "stopped": stopped, "runs": outcome.runs,
        "results": outcome.results, "closed": outcome.closed, "status": report::report(Path::new(&lab))?, }))?;
    Ok(match outcome.stopped {
        LoopStop::Budget => ExitCode::from(2),         _ => ExitCode::SUCCESS,     }) }
fn run_lock(lab: &str) -> HResult<std::fs::File> {
    let file = std::fs::File::create(Path::new(lab).join("run.lock"))
        .map_err(|error| Error::Runner(format!("cannot lock {lab}: {error}")))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Runner(format!(
            "{lab} is already being run by another harness run")),
        ),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(Error::Runner(format!("cannot lock {lab}: {error}"))) }
    } }
pub fn revise_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "revise", &["--commit", "--revises"], &[]);
    let _run_lock = run_lock(&lab)?;
    let commit = parsed.value("--commit").map(str::to_string);
    let revises = parsed.value("--revises").map(str::to_string);
    let evaluation = operations::revise(&spec_of(&lab), Path::new(&lab), commit.as_deref(), revises.as_deref())?;
    report::write_state(Path::new(&lab))?;
    operations::flush_narration();
    print_json(&evaluation_json(&evaluation))?;
    Ok(ExitCode::SUCCESS) }
pub fn promote_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "promote", &["--subject"], &["--approve"]);
    let subject = match parsed.value("--subject") { Some(subject) => subject.to_string(),
        None => return Ok(usage_error("harness promote <lab> --subject <repo> [--approve]")), };
    let commit = operations::promote(&spec_of(&lab), Path::new(&lab), Path::new(&subject), parsed.given("--approve"))?;
    report::write_state(Path::new(&lab))?;
    print_json(&serde_json::json!({ "subjectCommit": commit }))?;
    Ok(ExitCode::SUCCESS) }
pub fn close_command(args: &[String]) -> HResult<ExitCode> { let (_parsed, lab) = lab!(args, "close", &[], &[]);
    let closed = operations::close_generation(Path::new(&lab))?;
    report::write_state(Path::new(&lab))?;
    print_json(&serde_json::json!({ "generation": closed.generation, "reason": closed.reason, "archive": closed.archive,
    }))?;
    Ok(ExitCode::SUCCESS) }
pub fn correct_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "correct", &["--request", "--grounds"], &[]);
    let lab = match one_positional(&parsed, &lab, "correct") { Ok(lab) => lab, Err(code) => return Ok(code) };
    lab_of(&lab)?;
    let _run_lock = run_lock(&lab)?;
    let request_path = parsed.value("--request")
        .ok_or_else(|| Error::Runner("harness correct needs --request <file>".into()))?;
    let grounds_path = parsed.value("--grounds")
        .ok_or_else(|| Error::Runner("harness correct needs --grounds <file>".into()))?;
    let request = std::fs::read_to_string(request_path).map_err(|error| {
        Error::Runner(format!("cannot read --request file {request_path}: {error}"))     })?;
    let grounds = std::fs::read_to_string(grounds_path).map_err(|error| {
        Error::Runner(format!("cannot read --grounds file {grounds_path}: {error}"))     })?;
    if request.trim().is_empty() { return Err(Error::Runner("--request file is empty; a correction needs request text".into())); }
    if grounds.trim().is_empty() { return Err(Error::Runner("--grounds file is empty; a correction needs grounds text".into())); }
    let corrected = operations::correct(&spec_of(&lab), Path::new(&lab), &request, &grounds)?;
    report::write_state(Path::new(&lab))?;
    operations::flush_narration();
    print_json(&serde_json::json!({
        "generation": corrected.generation,
        "base": corrected.base,
        "keep": corrected.keep,
    }))?;
    Ok(ExitCode::SUCCESS) }
pub fn retro_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "retro", &["--generation"], &["--stdout"]);
    let lab = match one_positional(&parsed, &lab, "retro") { Ok(lab) => lab, Err(code) => return Ok(code) };
    lab_of(&lab)?;
    let json = crate::retro::run(Path::new(&lab), parsed.value("--generation"))?;
    println!("{json}");
    Ok(ExitCode::SUCCESS) }
pub fn prune_command(args: &[String]) -> HResult<ExitCode> {
    let parsed = match parse_args(args, &["--older-than"], &["--dry-run"]) {
        Ok(parsed) => parsed,         Err(message) => return Ok(usage_error(&message)),     };
    let parent = match parsed.positionals.as_slice() { [parent] => parent.clone(), _ => return Ok(usage_error(
            "usage: harness prune <labs_parent_dir> [--older-than DAYS] [--dry-run]")), };
    let days = match count(&parsed, "--older-than", 0) { Ok(days) => days,
        Err(message) => return Ok(usage_error(&message)),     };
    let report = operations::prune_labs(Path::new(&parent),
        days.unwrap_or(operations::PRUNE_DEFAULT_DAYS), parsed.given("--dry-run"))?;
    print_json(&report)?;
    Ok(ExitCode::SUCCESS) }
pub fn tui_command(args: &[String]) -> HResult<ExitCode> {
    let parent = match args.first() { Some(dir) => dir.as_str(), None => "." };
    let root = Path::new(parent).join(".harness").join("labs");
    if !root.is_dir() { return Ok(usage_error(&format!("{} holds no .harness/labs to show", root.display()))); }
    crate::tui::run(&root, Path::new(parent))?;
    Ok(ExitCode::SUCCESS) }
pub fn status_command(args: &[String]) -> HResult<ExitCode> {
    let parsed = match parse_args(args, &["--subject", "--parent"], &["--json"])
        .map_err(|message| usage_error(&message)) {
        Ok(parsed) => parsed,         Err(code) => return Ok(code),     };
    if parsed.positionals.is_empty() { return overview_command(&parsed); }
    let lab = match one_positional(&parsed, &parsed.positionals[0].clone(), "status") { Ok(lab) => lab, Err(code) => return Ok(code) };
    lab_of(&lab)?;
    let summary = report::report(Path::new(&lab))?;
    let mut value = serde_json::to_value(&summary)?;
    if let Some(subject) = parsed.value("--subject") {
        value["landed"] = serde_json::json!(crate::operations::landed(Path::new(&lab), Path::new(subject))?); }
    print_json(&value)?;
    Ok(ExitCode::SUCCESS) }
fn overview_command(parsed: &Parsed) -> HResult<ExitCode> {
    let parent = match parsed.value("--parent") {
        Some(parent) => PathBuf::from(parent),
        None => std::env::current_dir().map_err(Error::Io)?, };
    let root = parent.join(".harness").join("labs");
    if !root.is_dir() { return Ok(usage_error(&format!(
        "{} holds no .harness/labs to list; pass --parent <dir>", root.display()))); }
    let rows = overview::list(&root);
    if parsed.given("--json") { print_json(&serde_json::to_value(&rows)?)?; return Ok(ExitCode::SUCCESS); }
    let width = rows.iter().map(|row| row.name.len()).max().unwrap_or(4);
    for row in &rows {
        println!("{:<width$}  {:<7} {:<11} {}", row.name, row.status,
            row.last_event_at.as_deref().map(short_time).unwrap_or_else(|| "--".into()), row.detail,
            width = width); }
    let open = rows.iter().filter(|row| row.status == "open").count();
    let dead = rows.iter().filter(|row| row.status == "dead").count();
    println!("-- {} labs, {open} open, {dead} dead", rows.len());
    Ok(ExitCode::SUCCESS) }
fn short_time(iso: &str) -> String {
    match OffsetDateTime::parse(iso, &time::format_description::well_known::Rfc3339) {
        Ok(time) => format!("{:02}-{:02} {:02}:{:02}", u8::from(time.month()), time.day(), time.hour(), time.minute()),
        Err(_) => "--".into(), } }
pub fn measure_command(args: &[String]) -> HResult<ExitCode> {
    let (parsed, lab) = lab!(args, "measure", &["--work"], &[]);
    let work = match parsed.value("--work") { Some(work) => work.to_string(),
        None => return Ok(usage_error("harness measure <lab> --work <dir>")), };
    let (spec, spec_hash) = Spec::load(&spec_of(&lab))?;
    let blobs = BlobStore::new(Path::new(&lab).join("blobs"));
    let envelope = match measure::measure(&spec, Path::new(&work), &blobs)? {
        Outcome::Measured(measurement) => serde_json::json!({ "outcome": "measured", "specHash": spec_hash,
            "metrics": measurement.result.metrics, "gate": measurement.result.gate,
            "timing": measurement.result.timing, "evidence": evidence_json(&measurement.evidence),
        }),         Outcome::Crash { reason, evidence } => serde_json::json!({
            "outcome": "crash", "specHash": spec_hash, "reason": reason, "evidence": evidence_json(&evidence),
        }),         Outcome::Invalid { reason, evidence } => serde_json::json!({
            "outcome": "invalid", "specHash": spec_hash, "reason": reason, "evidence": evidence_json(&evidence),
        }),     };
    print_json(&envelope)?;
    Ok(match envelope["outcome"].as_str() { Some("measured") => ExitCode::SUCCESS, Some("crash") => ExitCode::from(3),
        _ => ExitCode::from(4),     }) }
pub fn sandbox_command(args: &[String]) -> HResult<ExitCode> { match args.first().map(String::as_str) {
        Some("setup") => sandbox::setup_cli(&args[1..])?, Some("teardown") => sandbox::teardown_cli(&args[1..])?,
        Some("status") => print_json(&sandbox::status_json()?)?, Some("exec") => { let mut rest = args[1..].to_vec();
            let mut argv: Vec<String> = Vec::new();
            if let Some(position) = rest.iter().position(|arg| arg == "--") { argv = rest.split_off(position + 1);
                rest.truncate(position); }
            let mut work = None;
            let mut timeout_sec = 30u64;
            let mut index = 0;
            while index < rest.len() { match rest[index].as_str() { "--work" => {
                        work = Some(PathBuf::from(flag_option(&rest, &mut index)?)); }
                    "--timeout" => { timeout_sec = flag_option(&rest, &mut index)?.parse().map_err(|_| {
                            Error::Runner("--timeout needs a number of seconds".into()) })?; }
                    other => { return Err(Error::Runner(format!( "unknown sandbox exec option {other}" ))); } } }
            let work = work.ok_or_else(|| Error::Runner("sandbox exec needs --work <dir>".into()))?;
            if argv.is_empty() { return Err(Error::Runner("sandbox exec needs `-- <argv>`".into())); }
            let run = sandbox::exec(&work, &argv, timeout_sec)?;
            print_json(&serde_json::json!({ "exitCode": run.exit_code, "timedOut": run.timed_out,
                "durationMs": run.duration_ms, "stdout": String::from_utf8_lossy(&run.stdout),
                "stderr": String::from_utf8_lossy(&run.stderr), }))?; }
        _ => { eprintln!("usage: harness sandbox <setup|teardown|status|exec>");
            return Ok(ExitCode::from(2)); } }
    Ok(ExitCode::SUCCESS) }
fn flag_option(args: &[String], index: &mut usize) -> HResult<String> { let name = &args[*index];
    *index += 1;
    let value = args.get(*index).cloned().ok_or_else(|| Error::Runner(format!("missing value for {name}")));
    *index += 1;
    value }
fn evaluation_json(evaluation: &operations::Evaluation) -> serde_json::Value { serde_json::json!({
        "candidate": evaluation.candidate, "verdict": evaluation.verdict, "reason": evaluation.reason,
        "closed": evaluation.closed, }) }
fn evidence_json(evidence: &measure::Evidence) -> serde_json::Value { serde_json::json!({
        "oracleStdout": evidence.oracle_stdout, "oracleStderr": evidence.oracle_stderr,
        "gateStdout": evidence.gate_stdout, "gateStderr": evidence.gate_stderr, "durationMs": evidence.duration_ms, }) }
#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn loop_usage_error_for_an_option_without_a_value() {
        for (option, _minimum) in [("--runs", 1u64), ("--wait", 0)] {
            let message = match parse_args(&args(&[option]), &["--runs", "--wait", "--task"], &[]) {
                Ok(_) => panic!("{option} without a value must not parse"),
                Err(message) => message,
            };
            assert!(message.contains(option), "{message}");
        }

        for option in ["--runs", "--wait"] {
            let code = run_command(&args(&["lab", "--task", "t.md", option])).unwrap();
            assert_eq!(code, ExitCode::from(2));
        }
    }

    #[test]
    fn loop_checks_its_options_before_the_task() {
        let code = run_command(&args(&["lab", "--runs", "0"])).unwrap();
        assert_eq!(code, ExitCode::from(2));

        let parsed =
            parse_args(&args(&["a-lab-that-does-not-exist"]), &["--runs", "--wait", "--task"], &[]).unwrap();
        let message = task_of(&parsed, "a-lab-that-does-not-exist").unwrap_err();
        assert!(message.contains("--task"), "{message}");
    }

    #[test]
    fn run_reads_the_auto_promote_marker() {
        let root = std::env::temp_dir().join(format!("harness-cli-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lab = root.join("lab");
        std::fs::create_dir_all(&lab).unwrap();
        assert_eq!(auto_promote_subject(lab.to_str().unwrap()), None);
        let subject = root.join("subject");
        let marker = lab.join("auto-promote");
        std::fs::write(&marker, format!("{}\n", subject.display())).unwrap();
        assert_eq!(auto_promote_subject(lab.to_str().unwrap()), Some(subject));
        std::fs::write(&marker, "   \n").unwrap();
        assert_eq!(auto_promote_subject(lab.to_str().unwrap()), None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn correct_reads_request_and_grounds_from_files() {
        let root = std::env::temp_dir().join(format!("harness-cli-correct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lab = root.join("lab");
        std::fs::create_dir_all(&lab).unwrap();
        std::fs::write(lab.join("spec.json"), "{}").unwrap();

        let missing_grounds = correct_command(&args(&[
            lab.to_str().unwrap(),
            "--request",
            root.join("request.txt").to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(missing_grounds.to_string().contains("--grounds"), "{missing_grounds}");

        let unreadable_request = correct_command(&args(&[
            lab.to_str().unwrap(),
            "--request",
            root.join("request.txt").to_str().unwrap(),
            "--grounds",
            root.join("grounds.txt").to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(
            unreadable_request.to_string().contains("cannot read --request file"),
            "{unreadable_request}"
        );

        std::fs::write(root.join("request.txt"), "raise the reps").unwrap();
        let unreadable_grounds = correct_command(&args(&[
            lab.to_str().unwrap(),
            "--request",
            root.join("request.txt").to_str().unwrap(),
            "--grounds",
            root.join("grounds.txt").to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(
            unreadable_grounds.to_string().contains("cannot read --grounds file"),
            "{unreadable_grounds}"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn correct_refuses_empty_request_and_grounds_files() {
        let root = std::env::temp_dir().join(format!("harness-cli-correct-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lab = root.join("lab");
        std::fs::create_dir_all(&lab).unwrap();
        std::fs::write(lab.join("spec.json"), "{}").unwrap();
        std::fs::write(root.join("request.txt"), "   \n").unwrap();
        std::fs::write(root.join("grounds.txt"), "the probes mislead").unwrap();

        let empty_request = correct_command(&args(&[
            lab.to_str().unwrap(),
            "--request",
            root.join("request.txt").to_str().unwrap(),
            "--grounds",
            root.join("grounds.txt").to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(empty_request.to_string().contains("--request file is empty"), "{empty_request}");

        std::fs::write(root.join("request.txt"), "raise the reps").unwrap();
        std::fs::write(root.join("grounds.txt"), "").unwrap();
        let empty_grounds = correct_command(&args(&[
            lab.to_str().unwrap(),
            "--request",
            root.join("request.txt").to_str().unwrap(),
            "--grounds",
            root.join("grounds.txt").to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(empty_grounds.to_string().contains("--grounds file is empty"), "{empty_grounds}");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn correct_refuses_while_a_run_holds_the_lock() {
        let root = std::env::temp_dir().join(format!("harness-cli-correct-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lab = root.join("lab");
        std::fs::create_dir_all(&lab).unwrap();
        std::fs::write(lab.join("spec.json"), "{}").unwrap();
        let request = root.join("request.txt");
        std::fs::write(&request, "raise the reps").unwrap();
        let grounds = root.join("grounds.txt");
        std::fs::write(&grounds, "the probes mislead").unwrap();

        let held = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(lab.join("run.lock"))
            .unwrap();
        held.try_lock().unwrap();

        let error = correct_command(&args(&[
            lab.to_str().unwrap(),
            "--request",
            request.to_str().unwrap(),
            "--grounds",
            grounds.to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(error.to_string().contains("already being run"), "{error}");

        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn propose_refuses_while_a_run_holds_the_lock() {
        let root = std::env::temp_dir().join(format!("harness-cli-propose-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lab = root.join("lab");
        std::fs::create_dir_all(&lab).unwrap();
        std::fs::write(lab.join("spec.json"), "{}").unwrap();

        let held = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(lab.join("run.lock"))
            .unwrap();
        held.try_lock().unwrap();

        let error = propose_command(&args(&[lab.to_str().unwrap()])).unwrap_err();
        assert!(error.to_string().contains("already being run"), "{error}");

        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn revise_refuses_while_a_run_holds_the_lock() {
        let root = std::env::temp_dir().join(format!("harness-cli-revise-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lab = root.join("lab");
        std::fs::create_dir_all(&lab).unwrap();
        std::fs::write(lab.join("spec.json"), "{}").unwrap();

        let held = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(lab.join("run.lock"))
            .unwrap();
        held.try_lock().unwrap();

        let error = revise_command(&args(&[lab.to_str().unwrap()])).unwrap_err();
        assert!(error.to_string().contains("already being run"), "{error}");

        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_rejects_bad_options() {
        for argv in [
            vec!["--older-than", "x"],
            vec!["a", "b"],
            vec![],
            vec!["a", "--dry-run", "b"],
        ] {
            let code = prune_command(&args(&argv)).unwrap();
            assert_eq!(code, ExitCode::from(2), "{argv:?}");
        }
    }
}
