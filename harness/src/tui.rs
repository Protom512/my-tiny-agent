use std::io::{Stdout, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use crate::lab::Lab;
use crossterm::event::{Event as TermEvent, KeyCode, KeyEventKind};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use harness_core::event::{Event, EventBody};
use harness_core::state::{Candidate, CandidateStatus, State};
use harness_core::{Error, Result};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Style, Stylize};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};
use ratatui::{Frame, Terminal};
use crate::spec::Spec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus { Candidates, Events }
#[derive(Debug)]
pub struct LabView {
    pub name: String,
    pub readable: bool,
    pub state_word: String,
    pub close_reason: String,
    pub candidate_total: usize,
    pub frontier: String,
    pub spent_seconds: f64,
    pub goal: String,
    pub target: String,
    pub pending_keep: Option<String>,
    pub info: Vec<String>,
    pub candidate_lines: Vec<String>,
    pub event_lines: Vec<String>,
}
impl LabView {
    fn unreadable(name: String) -> Self { Self { name, readable: false, state_word: "(unreadable)".into(),
        close_reason: "-".into(), candidate_total: 0, frontier: "-".into(), spent_seconds: 0.0,
        goal: "-".into(), target: "-".into(), pending_keep: None,
        info: vec!["(unreadable)".into()], candidate_lines: Vec::new(), event_lines: Vec::new() } }
}
pub fn run(labs_root: &Path, subject: &Path) -> Result<()> {
    let mut stdout = std::io::stdout();
    crossterm::terminal::enable_raw_mode()?;
    crossterm::execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    let outcome = drive(&mut terminal, labs_root, subject);
    crossterm::terminal::disable_raw_mode()?;
    crossterm::execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    outcome
}
fn drive(terminal: &mut Terminal<CrosstermBackend<Stdout>>, labs_root: &Path, subject: &Path) -> Result<()> {
    let mut labs = list_labs(labs_root);
    let mut selected = 0usize;
    let mut focus = Focus::Candidates;
    let mut notice = String::new();
    let mut table_state = TableState::default();
    let mut input: Option<String> = None;
    table_state.select((!labs.is_empty()).then_some(0));
    loop {
        terminal.draw(|frame| ui(frame, &labs, selected, focus, &notice, &mut table_state, input.as_deref()))?;
        if !crossterm::event::poll(Duration::from_millis(200))? { continue; }
        if let TermEvent::Key(key) = crossterm::event::read()? {
            if key.kind != KeyEventKind::Press { continue; }
            if let Some(line) = input.as_mut() {
                match key.code {
                    KeyCode::Char(c) => line.push(c),
                    KeyCode::Backspace => { line.pop(); }
                    KeyCode::Esc => { input = None; notice.clear(); }
                    KeyCode::Enter => {
                        let request = std::mem::take(&mut input).unwrap_or_default();
                        input = None;
                        if !request.trim().is_empty() {
                            return start_from_request(terminal, labs_root, subject, request.trim()); } }
                    _ => {} }
                continue; }
            match key.code {
                KeyCode::Char('q') => return Ok(()),
                KeyCode::Char('r') => { labs = list_labs(labs_root); reload(&labs, &mut selected, &mut table_state); }
                KeyCode::Char('n') => { input = Some(String::new()); notice = "request: (type the lab request in one line; Enter starts the drafting agent, Esc cancels)".into(); }
                KeyCode::Char('p') => { notice = if let Some(lab) = labs.get(selected) {
                        match promote_pending(labs_root, subject, &lab.name) {
                            Ok(commit) => format!("promoted {}", commit.get(..8).unwrap_or(&commit)),
                            Err(error) => error.to_string(),
                        }
                    } else { String::new() };
                    labs = list_labs(labs_root); reload(&labs, &mut selected, &mut table_state); }
                KeyCode::Down => { if selected + 1 < labs.len() { selected += 1; table_state.select(Some(selected)); } }
                KeyCode::Up => { selected = selected.saturating_sub(1); table_state.select(Some(selected)); }
                KeyCode::Tab => focus = if focus == Focus::Candidates { Focus::Events } else { Focus::Candidates },
                _ => {}
            }
        }
    }
}
fn start_from_request(terminal: &mut Terminal<CrosstermBackend<Stdout>>, labs_root: &Path, subject: &Path, request: &str) -> Result<()> {
    crossterm::terminal::disable_raw_mode()?;
    crossterm::execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let harness_root = labs_root.parent().unwrap_or(labs_root);
    let requests = harness_root.join("requests");
    std::fs::create_dir_all(&requests)
        .map_err(|error| Error::Runner(format!("cannot create {}: {error}", requests.display())))?;
    let request_path = requests.join(format!("nl-{stamp}.txt"));
    std::fs::write(&request_path, request)
        .map_err(|error| Error::Runner(format!("cannot write {}: {error}", request_path.display())))?;
    let out = labs_root.join(format!("lab-auto-{stamp}"));
    println!("starting a lab from the request at {} into {}", request_path.display(), out.display());
    println!("the drafting agent runs in this terminal; leave it alone until it finishes\n");
    std::io::stdout().flush().ok();
    let subject_text = subject.display().to_string();
    let out_text = out.display().to_string();
    let request_text = request_path.display().to_string();
    let outcome = crate::start::command(&["--subject".into(), subject_text, "--request".into(), request_text,
        "--out".into(), out_text, "--approve".into()]);
    match outcome {
        Ok(_) => println!("\nthe lab is open at {}; run `harness tui` to watch it", out.display()),
        Err(error) => println!("\nthe start failed: {error}\nrun `harness tui` to go back"), }
    Ok(()) }
fn reload(labs: &[LabView], selected: &mut usize, table_state: &mut TableState) {
    *selected = (*selected).min(labs.len().saturating_sub(1));
    table_state.select((!labs.is_empty()).then_some(*selected));
}
fn ui(frame: &mut Frame, labs: &[LabView], selected: usize, focus: Focus, notice: &str, table_state: &mut TableState, input: Option<&str>) {
    let areas = Layout::vertical([Constraint::Percentage(45), Constraint::Length(1), Constraint::Min(10)])
        .split(frame.area());
    let header = Row::new(["lab", "generation", "close", "candidates", "frontier", "seconds"]).bold();
    let widths = [Constraint::Length(24), Constraint::Length(14), Constraint::Length(12),
        Constraint::Length(11), Constraint::Length(16), Constraint::Length(10)];
    let rows = labs.iter().map(|lab| Row::new(vec![
        Cell::from(lab.name.clone()), Cell::from(lab.state_word.clone()),
        Cell::from(lab.close_reason.clone()), Cell::from(lab.candidate_total.to_string()),
        Cell::from(lab.frontier.clone()), Cell::from(format!("{:.1}", lab.spent_seconds))]));
    let table = Table::new(rows, widths).header(header)
        .block(Block::bordered().title("labs (r: reload, n: new lab, p: promote, q: quit)"))
        .row_highlight_style(Style::new().reversed());
    frame.render_stateful_widget(table, areas[0], table_state);
    let line = match input {
        Some(line) => format!("request: {line}_"),
        None => notice.to_string(),
    };
    frame.render_widget(Paragraph::new(line), areas[1]);
    let detail = labs.get(selected).map(|lab| detail(lab, focus)).unwrap_or_else(|| "no labs".into());
    let title = if focus == Focus::Candidates { "detail (candidates | tab: events | p: promote)" }
        else { "detail (events | tab: candidates | p: promote)" };
    frame.render_widget(Paragraph::new(detail).block(Block::bordered().title(title)), areas[2]);
}
fn detail(lab: &LabView, focus: Focus) -> String {
    let mut lines = lab.info.clone();
    match focus {
        Focus::Candidates => { lines.push(format!("candidates ({} shown)", lab.candidate_lines.len()));
            lines.extend(lab.candidate_lines.iter().cloned()); }
        Focus::Events => { lines.push("events".into());
            lines.extend(lab.event_lines.iter().cloned()); }
    }
    lines.join("\n")
}
pub fn list_labs(labs_root: &Path) -> Vec<LabView> {
    let mut names: Vec<PathBuf> = match std::fs::read_dir(labs_root) {
        Ok(entries) => entries.filter_map(|entry| entry.ok()).map(|entry| entry.path())
            .filter(|path| path.is_dir()).collect(),
        Err(_) => return Vec::new(),
    };
    names.sort();
    names.iter().map(|path| lab_view(path)).collect()
}
fn lab_view(path: &Path) -> LabView {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let Ok(spec_text) = std::fs::read_to_string(path.join("spec.json"))
        .and_then(|text| serde_json::from_str::<Spec>(&text).map_err(|_| std::io::Error::other("spec"))) else {
        return LabView::unreadable(name); };
    let Ok(state_text) = std::fs::read(path.join("state.json"))
        .and_then(|bytes| serde_json::from_slice::<State>(&bytes).map_err(|_| std::io::Error::other("state"))) else {
        return LabView::unreadable(name); };
    let events = match harness_core::log::load(&path.join("events.jsonl")) { Ok(events) => events,
        Err(_) => return LabView::unreadable(name) };
    let (generation_id, generation) = match state_text.current_generation.as_ref()
        .and_then(|id| state_text.generations.get(id)) {
        Some(generation) => (state_text.current_generation.clone().unwrap(), generation),
        None => match state_text.generations.iter().next_back() {
            Some((id, generation)) => (id.clone(), generation), None => return LabView::unreadable(name) } };
    let objective = spec_text.objective.metric.clone();
    let goal = task_goal(path);
    let target = spec_text.objective.target.map(|value| value.to_string()).unwrap_or_else(|| "-".into());
    let pending = pending_keep(&state_text).map(|candidate| candidate.id.clone());
    let baseline = generation.baseline_epochs.last().and_then(|epoch| epoch_value(epoch, &objective));
    let frontier_candidate = state_text.frontier.as_ref().and_then(|id| state_text.candidates.get(id));
    let frontier_value = frontier_candidate.and_then(|candidate| candidate_value(candidate, &objective));
    let frontier_word = frontier_candidate.map(|candidate| crate::worker::word(candidate.status)).unwrap_or_else(|| "-".into());
    let mut info = vec![
        format!("lab {name}"),
        format!("objective {} ({}) baseline={} frontier={}", objective,
            crate::worker::word(spec_text.objective.direction),
            baseline.map(|value| value.to_string()).unwrap_or_else(|| "-".into()),
            frontier_value.map(|value| value.to_string()).unwrap_or_else(|| "-".into())),
        format!("budget iterations {}/{} seconds {:.1}/{}", candidate_total(&state_text, &generation_id),
            generation.budget.max_iterations, generation.spent_seconds, generation.budget.max_seconds),
        format!("refusals {}", generation.refusals),
    ];
    if let Some(reason) = &generation.last_refusal { info.push(format!("last refusal {reason}")); }
    info.push(format!("goal {goal}"));
    info.push(format!("target {target}"));
    match &pending { Some(id) => info.push(format!("pending keep {id}")), None => info.push("pending keep -".into()) }
    let mut candidates = state_text.candidates_of(&generation_id);
    candidates.reverse();
    let candidate_lines: Vec<String> = candidates.iter().take(10).map(|candidate| {
        format!("{} {} {} {} {}", candidate.seq, candidate.id, crate::worker::word(candidate.status),
            candidate.commit.get(..8).unwrap_or(&candidate.commit),
            candidate_value(candidate, &objective).map(|value| value.to_string()).unwrap_or_else(|| "-".into()))
    }).collect();
    let event_lines: Vec<String> = events.iter().rev().take(5).rev().map(event_line).collect();
    LabView { name, readable: true, state_word: crate::worker::word(generation.status),
        close_reason: generation.close_reason.map(crate::worker::word).unwrap_or_else(|| "-".into()),
        candidate_total: candidate_total(&state_text, &generation_id), frontier: frontier_word,
        spent_seconds: generation.spent_seconds, goal, target, pending_keep: pending,
        info, candidate_lines, event_lines }
}
fn task_goal(lab_root: &Path) -> String {
    std::fs::read_to_string(lab_root.join("control").join("task.md"))
        .ok().and_then(|text| goal_line(&text)).unwrap_or_else(|| "-".into())
}
fn goal_line(text: &str) -> Option<String> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches('#').trim().to_string())
}
fn pending_keep(state: &State) -> Option<&Candidate> {
    let generation = state.current_generation.as_ref()
        .or_else(|| state.generations.keys().next_back())?;
    state.candidates_of(generation).into_iter().rev()
        .find(|candidate| candidate.status == CandidateStatus::Keep)
}
pub fn promote_pending(labs_root: &Path, subject: &Path, lab: &str) -> Result<String> {
    let lab = Lab::new(labs_root.join(lab));
    if pending_keep(&lab.state()?).is_none() {
        return Err(Error::Runner(format!(
            "{} holds no keep awaiting promotion", lab.root().display() ))); }
    crate::operations::promote(&lab.spec(), lab.root(), subject, true)
}
fn candidate_total(state: &State, generation: &str) -> usize {
    state.candidates.values().filter(|candidate| candidate.generation == generation).count() }
fn epoch_value(epoch: &harness_core::state::BaselineEpoch, objective: &str) -> Option<f64> {
    epoch.metrics.iter().find(|metric| metric.name == objective).map(|metric| metric.value) }
fn candidate_value(candidate: &Candidate, objective: &str) -> Option<f64> {
    candidate.metrics.iter().find(|metric| metric.name == objective).map(|metric| metric.value) }
fn event_line(event: &Event) -> String {
    match &event.body {
        EventBody::GenerationOpened(payload) => format!("generation_opened {} {}",
            crate::worker::word(payload.class), payload.base_commit),
        EventBody::GenerationClosed(payload) => format!("generation_closed {}", crate::worker::word(payload.reason)),
        EventBody::BaselineMeasured(payload) => format!("baseline_measured epoch {} reps {}", payload.epoch, payload.reps),
        EventBody::CandidateProposed(payload) => format!("candidate_proposed {} {}", payload.id, payload.commit),
        EventBody::CandidateMeasured(payload) => format!("candidate_measured {}", payload.id),
        EventBody::CandidateVerdict(payload) => format!("candidate_verdict {} {}", payload.id, crate::worker::word(payload.verdict)),
        EventBody::BudgetSpent(payload) => format!("budget_spent {:.1}s", payload.seconds),
        EventBody::ScopeChanged(payload) => format!("scope_changed {}", payload.scope.current.join(",")),
        EventBody::ProposalRefused(payload) => format!("proposal_refused {}", payload.reason),
        EventBody::RetroFailed(payload) => format!("retro_failed {}", payload.reason),
        EventBody::WorkerUsage(payload) => format!("worker_usage in {} out {} context {}",
            payload.tokens_in, payload.tokens_out, payload.context),
    }
}
pub fn missing_labs_root(parent: &str) -> Error {
    Error::Runner(format!("{parent} holds no .harness/labs to show"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root() -> PathBuf { std::env::temp_dir().join(format!("harness-tui-{}", uuid::Uuid::new_v4())) }

    const SPEC: &str = r#"{
        "schemaVersion": 1,
        "generation": { "class": "tune", "baseCommit": "abc", "budget": {
            "maxIterations": 5, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
            "scope": { "universe": ["result.json"], "current": ["result.json"] } },
        "objective": { "metric": "latency_ms", "direction": "lower", "reps": 3,
            "minEffect": 1.0, "maxRelativeSpread": 0.25 },
        "oracle": { "command": ["echo"], "timeoutSec": 30 },
        "gate": { "command": [], "timeoutSec": 30 }
    }"#;

    const STATE: &str = r#"{
        "generations": { "g1": { "id": "g1", "status": "open", "class": "tune", "specHash": "s",
            "oracleHash": "o", "gateHash": "g", "baseCommit": "abc",
            "baselineEpochs": [ { "epoch": 0, "reps": 3, "metrics": [
                { "name": "latency_ms", "value": 10.0, "direction": "lower" } ],
                "mad": { "latency_ms": 0.5 }, "modelState": { "kind": "unloaded" } } ],
            "budget": { "maxIterations": 5, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
            "scope": { "universe": [], "current": [] }, "spentSeconds": 12.5, "refusals": 1,
            "lastRefusal": "worker timed out" } },
        "candidates": {
            "c1": { "id": "c1", "generation": "g1", "commit": "1111111222233334444", "parent": null,
                "revises": null, "status": "keep", "metrics": [
                    { "name": "latency_ms", "value": 8.0, "direction": "lower" } ],
                "gate": { "status": "pass", "failures": [] }, "baselineEpoch": 0, "seq": 1 },
            "c2": { "id": "c2", "generation": "g1", "commit": "2222222111133334444", "parent": "c1",
                "revises": "c1", "status": "reject_metric", "metrics": [
                    { "name": "latency_ms", "value": 9.0, "direction": "lower" } ],
                "gate": { "status": "pass", "failures": [] }, "baselineEpoch": 0, "seq": 2 } },
        "currentGeneration": "g1", "frontier": "c1"
    }"#;

    fn event_line_json(kind: &str, payload: &str) -> String {
        format!(r#"{{"schemaVersion":1,"eventId":"e-{kind}","at":"2026-12-01T00:00:00Z","generation":"g1","type":"{kind}","payload":{payload}}}"#)
    }

    fn write_lab(lab: &Path, events: &[String]) {
        write_lab_files(lab, SPEC, STATE, events);
    }

    fn write_lab_files(lab: &Path, spec: &str, state: &str, events: &[String]) {
        fs::create_dir_all(lab).unwrap();
        fs::write(lab.join("spec.json"), spec).unwrap();
        fs::write(lab.join("state.json"), state).unwrap();
        fs::write(lab.join("events.jsonl"), events.join("\n") + "\n").unwrap();
    }

    fn write_task(lab: &Path, text: &str) {
        fs::create_dir_all(lab.join("control")).unwrap();
        fs::write(lab.join("control").join("task.md"), text).unwrap();
    }

    fn spec_with_target(target: Option<f64>) -> String {
        let mut value = serde_json::json!({
            "schemaVersion": 1,
            "generation": { "class": "tune", "baseCommit": "abc", "budget": {
                "maxIterations": 5, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
                "scope": { "universe": ["result.json"], "current": ["result.json"] } },
            "objective": { "metric": "latency_ms", "direction": "lower", "reps": 3,
                "minEffect": 0.02, "maxRelativeSpread": 0.1 },
            "oracle": { "command": ["echo"], "timeoutSec": 30, "network": "offline" },
            "gate": { "command": ["echo"], "timeoutSec": 30 }
        });
        if let Some(target) = target { value["objective"]["target"] = serde_json::json!(target); }
        value.to_string()
    }

    fn measured_events(class: &str, verdict: &str) -> Vec<String> {
        let opened = serde_json::json!({"id":"g1","class":class,"specHash":"s","oracleHash":"o",
            "gateHash":"g","baseCommit":"abc","budget":{
            "maxIterations":5,"maxSeconds":60,"maxTokens":1000,"revisionCap":2},
            "scope":{"universe":[],"current":[]}}).to_string();
        let baseline = serde_json::json!({"epoch":0,"reps":3,"metrics":[
            {"name":"latency_ms","value":10.0,"direction":"lower"}],
            "mad":{"latency_ms":0.5},"modelState":{"kind":"unloaded"}}).to_string();
        let proposed = serde_json::json!({"id":"c1","commit":"1111111222233334444"}).to_string();
        let measured = serde_json::json!({"id":"c1","metrics":[
            {"name":"latency_ms","value":8.0,"direction":"lower"}],
            "gate":{"status":"pass","failures":[]},"baselineEpoch":0}).to_string();
        let verdict_json = serde_json::json!({"id":"c1","verdict":verdict}).to_string();
        vec![
            event_line_json("generation_opened", &opened),
            event_line_json("baseline_measured", &baseline),
            event_line_json("candidate_proposed", &proposed),
            event_line_json("candidate_measured", &measured),
            event_line_json("candidate_verdict", &verdict_json),
        ]
    }

    fn fixture_events() -> Vec<String> {
        vec![
            event_line_json("generation_opened",
                r#"{"id":"g1","class":"tune","specHash":"s","oracleHash":"o","gateHash":"g","baseCommit":"abc","budget":{"maxIterations":5,"maxSeconds":60,"maxTokens":1000,"revisionCap":2},"scope":{"universe":[],"current":[]}}"#),
            event_line_json("budget_spent", r#"{"seconds":1.5}"#),
            event_line_json("budget_spent", r#"{"seconds":2.0}"#),
            event_line_json("candidate_proposed", r#"{"id":"c1","commit":"1111111222233334444"}"#),
            event_line_json("candidate_verdict", r#"{"id":"c1","verdict":"keep"}"#),
            event_line_json("proposal_refused", r#"{"reason":"worker was silent"}"#),
        ]
    }

    #[test]
    fn tui_shows_the_task_goal() {
        let root = temp_root();
        let lab = root.join("alpha");
        write_lab(&lab, &fixture_events());
        write_task(&lab, "# Core 6: the harness stops hoarding build artifacts and prunes stale archives\n\n## Why\n\nbuild artifacts pile up\n");
        let view = lab_view(&lab);
        assert!(view.readable);
        assert_eq!(view.goal, "Core 6: the harness stops hoarding build artifacts and prunes stale archives");
        assert!(view.info.contains(&format!("goal {}", view.goal)));

        let heading = root.join("heading");
        write_lab(&heading, &fixture_events());
        write_task(&heading, "### Second level goal\n");
        assert_eq!(lab_view(&heading).goal, "Second level goal");

        let bare = root.join("bare");
        write_lab(&bare, &fixture_events());
        let view = lab_view(&bare);
        assert!(view.readable);
        assert_eq!(view.goal, "-");

        let blocked = root.join("blocked");
        write_lab(&blocked, &fixture_events());
        fs::create_dir_all(blocked.join("control").join("task.md")).unwrap();
        let view = lab_view(&blocked);
        assert!(view.readable);
        assert_eq!(view.goal, "-");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tui_shows_target_and_pending_keep() {
        let root = temp_root();
        let lab = root.join("alpha");
        write_lab(&lab, &fixture_events());
        fs::write(lab.join("spec.json"), spec_with_target(Some(5.0))).unwrap();
        let view = lab_view(&lab);
        assert_eq!(view.target, "5");
        assert_eq!(view.pending_keep.as_deref(), Some("c1"));
        assert!(view.info.contains(&"target 5".to_string()));
        assert!(view.info.contains(&"pending keep c1".to_string()));

        fs::write(lab.join("spec.json"), spec_with_target(None)).unwrap();
        let view = lab_view(&lab);
        assert_eq!(view.target, "-");
        assert_eq!(view.pending_keep.as_deref(), Some("c1"));

        let mut state: serde_json::Value = serde_json::from_str(STATE).unwrap();
        state["candidates"]["c3"] = serde_json::json!({
            "id": "c3", "generation": "g1", "commit": "33333333111122223333", "parent": "c2",
            "revises": "c2", "status": "keep", "metrics": [
                { "name": "latency_ms", "value": 6.0, "direction": "lower" }],
            "gate": { "status": "pass", "failures": [] }, "baselineEpoch": 0, "seq": 3 });
        state["frontier"] = serde_json::json!("c3");
        fs::write(lab.join("state.json"), state.to_string()).unwrap();
        let view = lab_view(&lab);
        assert_eq!(view.pending_keep.as_deref(), Some("c3"));
        assert!(view.info.contains(&"pending keep c3".to_string()));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tui_promote_selection_requires_a_pending_keep() {
        let root = temp_root();
        let subject = root.join("subject");
        fs::create_dir_all(&subject).unwrap();
        fs::write(subject.join("marker.txt"), "untouched").unwrap();

        let no_keep = root.join("no-keep");
        write_lab_files(&no_keep, &spec_with_target(None), STATE,
            &measured_events("tune", "reject_metric"));
        let error = promote_pending(&root, &subject, "no-keep").unwrap_err().to_string();
        assert!(error.contains("no keep awaiting promotion"), "{error}");
        assert_eq!(fs::read_dir(&subject).unwrap().count(), 1);

        let pending = root.join("pending");
        write_lab_files(&pending, &spec_with_target(None), STATE,
            &measured_events("optimize", "keep"));
        let error = promote_pending(&root, &subject, "pending").unwrap_err().to_string();
        assert!(!error.contains("human approval"), "{error}");
        assert!(!error.contains("no keep awaiting promotion"), "{error}");
        assert_eq!(fs::read_to_string(subject.join("marker.txt")).unwrap(), "untouched");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_readable_lab_is_summarized_from_its_files() {
        let root = temp_root();
        let lab = root.join("alpha");
        write_lab(&lab, &fixture_events());
        let view = lab_view(&lab);
        assert_eq!(view.name, "alpha");
        assert!(view.readable);
        assert_eq!(view.state_word, "open");
        assert_eq!(view.close_reason, "-");
        assert_eq!(view.candidate_total, 2);
        assert_eq!(view.frontier, "keep");
        assert_eq!(view.spent_seconds, 12.5);
        assert_eq!(view.info[1], "objective latency_ms (lower) baseline=10 frontier=8");
        assert_eq!(view.info[2], "budget iterations 2/5 seconds 12.5/60");
        assert_eq!(view.candidate_lines, vec![
            "2 c2 reject_metric 22222221 9",
            "1 c1 keep 11111112 8",
        ]);
        assert_eq!(view.event_lines.len(), 5);
        assert_eq!(view.event_lines[0], "budget_spent 1.5s");
        assert_eq!(view.event_lines[4], "proposal_refused worker was silent");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_lab_is_marked_unreadable() {
        let root = temp_root();
        let lab = root.join("broken");
        fs::create_dir_all(&lab).unwrap();
        fs::write(lab.join("state.json"), "not json").unwrap();
        let view = lab_view(&lab);
        assert!(!view.readable);
        assert_eq!(view.state_word, "(unreadable)");
        assert_eq!(view.info, vec!["(unreadable)"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn labs_are_listed_sorted_and_files_are_skipped() {
        let root = temp_root();
        write_lab(&root.join("beta"), &fixture_events());
        write_lab(&root.join("alpha"), &fixture_events());
        fs::write(root.join("notes.txt"), "not a lab").unwrap();
        let views = list_labs(&root);
        let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
        assert!(views.iter().all(|view| view.readable));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_labs_root_maps_to_a_runner_error() {
        let error = missing_labs_root("here").to_string();
        assert_eq!(error, "runner: here holds no .harness/labs to show");
    }

    #[test]
    fn events_are_summarized_with_their_type_and_payload() {
        fn event(body: EventBody) -> Event {
            Event { schema_version: 1, event_id: "e".into(), at: "2026-12-01T00:00:00Z".into(),
                generation: Some("g1".into()), body }
        }
        assert_eq!(event_line(&event(EventBody::BudgetSpent(
            harness_core::event::BudgetSpent { seconds: 0.25 }))), "budget_spent 0.2s");
        assert_eq!(event_line(&event(EventBody::CandidateVerdict(
            harness_core::event::CandidateVerdict { id: "c9".into(), verdict: harness_core::state::Verdict::RejectGate }))),
            "candidate_verdict c9 reject_gate");
        assert_eq!(event_line(&event(EventBody::GenerationClosed(
            harness_core::event::GenerationClosed { reason: harness_core::state::CloseReason::Stalled }))),
            "generation_closed stalled");
    }
}
