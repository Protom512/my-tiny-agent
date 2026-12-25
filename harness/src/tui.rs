use crate::lab::Lab;
use crate::spec::Spec;
use std::io::Stdout;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyEventKind};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use harness_core::event::{Event, EventBody};
use harness_core::state::{Candidate, CandidateStatus};
use harness_core::{Error, Result};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Style, Stylize};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{Frame, Terminal};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    Quit,
    Request(String),
    Promote(String),
    Close(String),
}

#[derive(Debug, Clone)]
pub struct LabView {
    pub name: String,
    pub status: String,
    pub generation: String,
    pub objective: String,
    pub baseline: String,
    pub frontier: String,
    pub frontier_word: String,
    pub candidate_total: usize,
    pub max_iterations: u32,
    pub max_seconds: u64,
    pub spent_seconds: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub context: u64,
    pub goal: String,
    pub target: String,
    pub pending_keep: Option<String>,
    pub info: Vec<String>,
    pub candidate_lines: Vec<String>,
    pub event_lines: Vec<String>,
}

#[derive(Debug)]
pub struct App {
    labs_root: PathBuf,
    subject: PathBuf,
    labs: Vec<LabView>,
    selected: usize,
    table_state: TableState,
    notice: String,
    input: Option<String>,
}

impl App {
    pub fn new(labs_root: &Path, subject: &Path) -> App {
        let mut app = App {
            labs_root: labs_root.to_path_buf(),
            subject: subject.to_path_buf(),
            labs: Vec::new(),
            selected: 0,
            table_state: TableState::default(),
            notice: String::new(),
            input: None,
        };
        app.reload();
        app
    }

    pub fn reload(&mut self) {
        let previous = self.selected_lab();
        self.labs = list_labs(&self.labs_root);
        if let Some(name) = previous {
            if let Some(index) = self.labs.iter().position(|lab| lab.name == name) {
                self.selected = index;
            } else if self.selected >= self.labs.len() {
                self.selected = self.labs.len().saturating_sub(1);
            }
        } else if self.selected >= self.labs.len() {
            self.selected = self.labs.len().saturating_sub(1);
        }
        self.table_state.select((!self.labs.is_empty()).then_some(self.selected));
    }

    pub fn selected(&self) -> Option<usize> {
        if self.labs.is_empty() { None } else { Some(self.selected) }
    }

    pub fn selected_lab(&self) -> Option<String> {
        self.labs.get(self.selected).map(|lab| lab.name.clone())
    }

    pub fn key(&mut self, key: KeyEvent) -> Effect {
        if let Some(line) = self.input.as_mut() {
            match key.code {
                KeyCode::Char(c) => { line.push(c); }
                KeyCode::Backspace => { line.pop(); }
                KeyCode::Esc => {
                    self.input = None;
                    self.notice.clear();
                }
                KeyCode::Enter => {
                    let line = self.input.take().unwrap_or_default();
                    let request = line.trim().to_string();
                    if !request.is_empty() {
                        self.notice.clear();
                        return Effect::Request(request);
                    }
                }
                _ => {}
            }
            return Effect::None;
        }
        match key.code {
            KeyCode::Char('q') => Effect::Quit,
            KeyCode::Char('r') => {
                self.reload();
                Effect::None
            }
            KeyCode::Char('n') => {
                self.input = Some(String::new());
                self.notice = "request: (type the lab request in one line; Enter starts the drafting agent, Esc cancels)".into();
                Effect::None
            }
            KeyCode::Char('p') => self.selected_lab().map(Effect::Promote).unwrap_or(Effect::None),
            KeyCode::Char('c') => self.selected_lab().map(Effect::Close).unwrap_or(Effect::None),
            KeyCode::Down => {
                if self.selected + 1 < self.labs.len() {
                    self.selected += 1;
                    self.table_state.select(Some(self.selected));
                }
                Effect::None
            }
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                self.table_state.select((!self.labs.is_empty()).then_some(self.selected));
                Effect::None
            }
            _ => Effect::None,
        }
    }

    pub fn render(&mut self, frame: &mut Frame) {
        let areas = Layout::vertical([
            Constraint::Percentage(30),
            Constraint::Length(1),
            Constraint::Min(10),
            Constraint::Length(1),
        ])
        .split(frame.area());
        let header = Row::new([
            "lab", "status", "generation", "candidates", "baseline", "frontier", "objective", "budget",
            "usage", "goal",
        ])
        .bold();
        let widths = [
            Constraint::Length(16),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(18),
            Constraint::Length(16),
            Constraint::Length(22),
            Constraint::Min(10),
        ];
        let rows: Vec<Row> = self.labs.iter().map(|lab| {
            Row::new(vec![
                Cell::from(lab.name.clone()),
                Cell::from(lab.status.clone()),
                Cell::from(lab.generation.clone()),
                Cell::from(lab.candidate_total.to_string()),
                Cell::from(lab.baseline.clone()),
                Cell::from(lab.frontier.clone()),
                Cell::from(lab.objective.clone()),
                Cell::from(format!(
                    "{:.1}s {}/{}",
                    lab.spent_seconds, lab.candidate_total, lab.max_iterations
                )),
                Cell::from(format!("{} / {} / {}", lab.tokens_in, lab.tokens_out, lab.context)),
                Cell::from(lab.goal.clone()),
            ])
        }).collect();
        let table = Table::new(rows, widths)
            .header(header)
            .block(Block::bordered().title("labs"))
            .row_highlight_style(Style::new().reversed());
        frame.render_stateful_widget(table, areas[0], &mut self.table_state);
        let line = match self.input.as_deref() {
            Some(line) => format!("request: {line}_"),
            None => self.notice.clone(),
        };
        frame.render_widget(Paragraph::new(line), areas[1]);
        let detail_text = self.labs.get(self.selected).map(detail).unwrap_or_else(|| "no labs".into());
        frame.render_widget(
            Paragraph::new(detail_text)
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title("detail (candidates + events)")),
            areas[2],
        );
        frame.render_widget(
            Paragraph::new("q quit  r reload  n new request  p promote  c close  up/down select"),
            areas[3],
        );
    }

    fn drive(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        loop {
            terminal.draw(|frame| self.render(frame))?;
            if !crossterm::event::poll(Duration::from_millis(1000))? {
                self.reload();
                continue;
            }
            let effect = match crossterm::event::read()? {
                TermEvent::Key(key) if key.kind == KeyEventKind::Press => self.key(key),
                _ => continue,
            };
            match effect {
                Effect::None => {}
                Effect::Quit => return Ok(()),
                Effect::Request(request) => {
                    self.notice = match run_request(&self.labs_root, &self.subject, &request) {
                        Ok(line) => line,
                        Err(error) => error.to_string(),
                    };
                    self.reload();
                }
                Effect::Promote(_) | Effect::Close(_) => {
                    let outcome = perform(&effect, &self.labs_root, &self.subject);
                    self.notice = match &effect {
                        Effect::Promote(name) => match outcome {
                            Ok(()) => format!("promoted {name}"),
                            Err(error) => error.to_string(),
                        },
                        Effect::Close(name) => match outcome {
                            Ok(()) => format!("closed {name}"),
                            Err(error) => error.to_string(),
                        },
                        _ => String::new(),
                    };
                    self.reload();
                }
            }
        }
    }
}

pub fn lab_subject(lab_root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(lab_root.join("subject")).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

pub fn record_request(labs_root: &Path, request: &str) -> Result<PathBuf> {
    let mut stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let harness_root = labs_root.parent().unwrap_or(labs_root);
    let requests = harness_root.join("requests");
    std::fs::create_dir_all(&requests)
        .map_err(|error| Error::Runner(format!("cannot create {}: {error}", requests.display())))?;
    let request_path = loop {
        let candidate = requests.join(format!("nl-{stamp}.txt"));
        if !candidate.exists() {
            break candidate;
        }
        stamp += 1;
    };
    std::fs::write(&request_path, request)
        .map_err(|error| Error::Runner(format!("cannot write {}: {error}", request_path.display())))?;
    Ok(request_path)
}

fn harness_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_stem().and_then(|stem| stem.to_str()) == Some("harness") {
            return exe;
        }
        if let Some(dir) = exe.parent() {
            for candidate_dir in [Some(dir), dir.parent()] {
                let Some(candidate_dir) = candidate_dir else { continue };
                for name in ["harness.exe", "harness"] {
                    let candidate = candidate_dir.join(name);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in ["harness.exe", "harness.cmd", "harness.bat", "harness"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    if let Some(workspace) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        for profile in ["debug", "release"] {
            for name in ["harness.exe", "harness"] {
                let candidate = workspace.join("target").join(profile).join(name);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from("harness")
}

pub fn run_request(labs_root: &Path, subject: &Path, request: &str) -> Result<String> {
    let request_path = record_request(labs_root, request)?;
    let label = request_path.file_stem().and_then(|stem| stem.to_str()).unwrap_or("nl");
    let stamp = label.strip_prefix("nl-").unwrap_or(label);
    let out = labs_root.join(format!("lab-auto-{stamp}"));
    let subject_text = subject.display().to_string();
    let request_text = request_path.display().to_string();
    let out_text = out.display().to_string();
    let mut command = std::process::Command::new(harness_binary());
    command.args([
        "start",
        "--subject",
        &subject_text,
        "--request",
        &request_text,
        "--out",
        &out_text,
        "--approve",
    ]);
    let output = match crate::job::silent(&mut command)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(error) => return Ok(format!("start failed: {error}")),
    };
    if output.status.success() {
        return Ok(out
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| out.display().to_string()));
    }
    let recorded = std::fs::read_to_string(out.join(crate::overview::FAILURE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value["reason"].as_str().map(str::trim).filter(|reason| !reason.is_empty()).map(str::to_string));
    if let Some(reason) = recorded {
        return Ok(reason);
    }
    for stream in [&output.stderr, &output.stdout] {
        let text = String::from_utf8_lossy(stream);
        if let Some(line) = text.lines().rev().map(str::trim).find(|line| !line.is_empty()) {
            return Ok(line.to_string());
        }
    }
    Ok(format!("start exited with {}", output.status))
}

pub fn perform(effect: &Effect, labs_root: &Path, subject: &Path) -> Result<()> {
    match effect {
        Effect::Promote(name) => {
            let root = labs_root.join(name);
            let lab_subject_path = lab_subject(&root).ok_or_else(|| Error::Runner(format!(
                "the lab {name} has no subject file recording its subject; initialize the lab again"
            )))?;
            let lab = Lab::new(&root);
            crate::operations::promote(&lab.spec(), lab.root(), &lab_subject_path, true)?;
            Ok(())
        }
        Effect::Close(name) => {
            crate::operations::close_generation(&labs_root.join(name))?;
            Ok(())
        }
        Effect::Request(request) => {
            run_request(labs_root, subject, request)?;
            Ok(())
        }
        Effect::None | Effect::Quit => Ok(()),
    }
}

pub fn run(labs_root: &Path, subject: &Path) -> Result<()> {
    let mut stdout = std::io::stdout();
    crossterm::terminal::enable_raw_mode()?;
    crossterm::execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    let mut app = App::new(labs_root, subject);
    let outcome = app.drive(&mut terminal);
    crossterm::terminal::disable_raw_mode()?;
    crossterm::execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    outcome
}

fn detail(lab: &LabView) -> String {
    let mut lines = lab.info.clone();
    lines.push(format!("candidates ({} shown)", lab.candidate_lines.len()));
    lines.extend(lab.candidate_lines.iter().cloned());
    lines.push("events".into());
    lines.extend(lab.event_lines.iter().cloned());
    lines.join("\n")
}

pub fn list_labs(labs_root: &Path) -> Vec<LabView> {
    crate::overview::list(labs_root)
        .into_iter()
        .map(|line| lab_view(labs_root, line))
        .collect()
}

fn lab_view(labs_root: &Path, line: crate::overview::LabLine) -> LabView {
    let path = labs_root.join(&line.name);
    let spec = Spec::load(&path.join("spec.json")).ok().map(|(spec, _)| spec);
    let events = harness_core::log::load(&path.join("events.jsonl")).unwrap_or_default();
    let lab = Lab::new(&path);
    let state = lab.state().ok();
    let chosen_id = state.as_ref().and_then(|state| {
        if let Some(id) = &state.current_generation {
            if state.generations.contains_key(id) {
                return Some(id.clone());
            }
        }
        state.generations.values().max_by_key(|generation| generation.opened_at.clone())
            .map(|generation| generation.id.clone())
    });
    let generation_id = chosen_id.clone().unwrap_or_else(|| "-".into());
    let generation = chosen_id.as_deref().and_then(|id| state.as_ref()?.generations.get(id));
    let metric = spec.as_ref().map(|spec| spec.objective.metric.clone()).unwrap_or_else(|| "-".into());
    let direction = spec.as_ref().map(|spec| crate::worker::word(spec.objective.direction))
        .unwrap_or_else(|| "-".into());
    let objective = format!("{metric} {direction}");
    let goal = task_goal(&path);
    let target = spec.as_ref().and_then(|spec| spec.objective.target)
        .map(|value| value.to_string()).unwrap_or_else(|| "-".into());
    let baseline_value = generation.and_then(|generation| generation.baseline_epochs.last())
        .and_then(|epoch| epoch_value(epoch, &metric));
    let frontier_candidate = state.as_ref()
        .and_then(|state| state.frontier.as_ref().and_then(|id| state.candidates.get(id)));
    let frontier_word = frontier_candidate.map(|candidate| crate::worker::word(candidate.status))
        .unwrap_or_else(|| "-".into());
    let frontier_value = frontier_candidate.and_then(|candidate| candidate_value(candidate, &metric));
    let baseline = number_text(baseline_value);
    let frontier = number_text(frontier_value);
    let candidates = chosen_id.as_deref().filter(|_| state.is_some())
        .map(|generation| state.as_ref().unwrap().candidates_of(generation))
        .unwrap_or_default();
    let candidate_total = candidates.len();
    let pending_keep = candidates.iter().rev().find(|candidate| candidate.status == CandidateStatus::Keep)
        .map(|candidate| candidate.id.clone());
    let max_iterations = generation.map(|generation| generation.budget.max_iterations)
        .or_else(|| spec.as_ref().map(|spec| spec.generation.budget.max_iterations))
        .unwrap_or(0);
    let max_seconds = generation.map(|generation| generation.budget.max_seconds)
        .or_else(|| spec.as_ref().map(|spec| spec.generation.budget.max_seconds))
        .unwrap_or(0);
    let spent_seconds = generation.map(|generation| generation.spent_seconds).unwrap_or(0.0);
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut context = 0u64;
    for event in &events {
        if let EventBody::WorkerUsage(payload) = &event.body {
            tokens_in += payload.tokens_in;
            tokens_out += payload.tokens_out;
            context += payload.context;
        }
    }
    let status_line = if line.status == "open" {
        "status open".to_string()
    } else {
        format!("status {} {}", line.status, line.detail)
    };
    let mut info = vec![
        format!("lab {}", line.name),
        status_line,
        format!("generation {generation_id} frontier {frontier_word}"),
        format!("objective {objective} baseline={baseline} frontier={frontier}"),
        format!(
            "budget iterations {candidate_total}/{max_iterations} seconds {:.1}/{max_seconds}",
            spent_seconds
        ),
        format!("usage tokens in {tokens_in} out {tokens_out} context {context}"),
        format!("goal {goal}"),
        format!("target {target}"),
        match &pending_keep {
            Some(id) => format!("pending keep {id}"),
            None => "pending keep -".into(),
        },
        format!("refusals {}", generation.map(|generation| generation.refusals).unwrap_or(0)),
    ];
    if let Some(reason) = generation.and_then(|generation| generation.last_refusal.clone()) {
        info.push(format!("last refusal {reason}"));
    }
    let mut candidate_slice: Vec<&Candidate> = candidates;
    candidate_slice.reverse();
    let candidate_lines: Vec<String> = candidate_slice.iter().take(10).map(|candidate| {
        format!(
            "{} {} {} {} {}",
            candidate.seq,
            candidate.id,
            crate::worker::word(candidate.status),
            candidate.commit.get(..8).unwrap_or(&candidate.commit),
            number_text(candidate_value(candidate, &metric))
        )
    }).collect();
    let event_lines: Vec<String> = events.iter().rev().take(5).rev().map(event_line).collect();
    LabView {
        name: line.name,
        status: line.status,
        generation: generation_id,
        objective,
        baseline,
        frontier,
        frontier_word,
        candidate_total,
        max_iterations,
        max_seconds,
        spent_seconds,
        tokens_in,
        tokens_out,
        context,
        goal,
        target,
        pending_keep,
        info,
        candidate_lines,
        event_lines,
    }
}

fn number_text(value: Option<f64>) -> String {
    value.map(|value| value.to_string()).unwrap_or_else(|| "-".into())
}

fn task_goal(lab_root: &Path) -> String {
    let candidates = [lab_root.join("control").join("task.md"), lab_root.join("task.md")];
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(line) = goal_line(&text) {
                return line;
            }
        }
    }
    "-".into()
}

fn goal_line(text: &str) -> Option<String> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches('#').trim().to_string())
}

fn epoch_value(epoch: &harness_core::state::BaselineEpoch, objective: &str) -> Option<f64> {
    epoch.metrics.iter().find(|metric| metric.name == objective).map(|metric| metric.value)
}

fn candidate_value(candidate: &Candidate, objective: &str) -> Option<f64> {
    candidate.metrics.iter().find(|metric| metric.name == objective).map(|metric| metric.value)
}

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
        EventBody::PromoteBlocked(payload) => format!("promote_blocked {} {}", payload.id, payload.reason),
        EventBody::ReviewNotes(payload) => format!("review_notes {} {}", payload.id, payload.reason),
        EventBody::RetroFailed(payload) => format!("retro_failed {}", payload.reason),
        EventBody::WorkerUsage(payload) => format!("worker_usage in {} out {} context {}",
            payload.tokens_in, payload.tokens_out, payload.context),
        EventBody::InstructionCorrected(payload) => format!("instruction_corrected {}", payload.request),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use harness_core::result::{Direction, GateResult, Metric};
    use harness_core::state::{Budget, ModelState, Scope, State, TransformClass};
    use ratatui::backend::TestBackend;
    use std::collections::BTreeMap;

    const SPEC: &str = r#"{
        "schemaVersion": 1,
        "generation": { "class": "tune", "baseCommit": "abc", "budget": {
            "maxIterations": 5, "maxSeconds": 60, "maxTokens": 1000, "revisionCap": 2 },
            "scope": { "universe": ["result.json"], "current": ["result.json"] } },
        "objective": { "metric": "latency_ms", "direction": "lower", "reps": 3,
            "minEffect": 0.02, "maxRelativeSpread": 0.25 },
        "oracle": { "command": ["echo"], "timeoutSec": 30 },
        "gate": { "command": ["echo"], "timeoutSec": 30 }
    }"#;

    fn temp_root() -> PathBuf {
        std::env::temp_dir().join(format!("harness-tui-{}", uuid::Uuid::new_v4()))
    }

    fn metric(value: f64) -> Metric {
        Metric { name: "latency_ms".into(), value, unit: None, direction: Direction::Lower }
    }

    fn append(lab: &Path, state: &mut State, generation: Option<&str>, body: EventBody) {
        let event = Event::with_generation(generation.map(str::to_string), body).unwrap();
        Lab::new(lab).append(state, event).unwrap();
    }

    fn write_lab(lab: &Path) {
        std::fs::create_dir_all(lab).unwrap();
        std::fs::write(lab.join("spec.json"), SPEC).unwrap();
        let mut state = State::default();
        let budget = Budget { max_iterations: 5, max_seconds: 60, max_tokens: 1000, revision_cap: 2 };
        append(lab, &mut state, Some("g1"), EventBody::GenerationOpened(
            harness_core::event::GenerationOpened {
                id: "g1".into(), class: TransformClass::Tune, spec_hash: "s".into(),
                oracle_hash: "o".into(), gate_hash: "g".into(), base_commit: "abc".into(),
                budget, scope: Scope::default(),
            }));
        append(lab, &mut state, Some("g1"), EventBody::BaselineMeasured(
            harness_core::event::BaselineMeasured {
                epoch: 0, reps: 3, metrics: vec![metric(10.0)],
                mad: BTreeMap::from([("latency_ms".to_string(), 0.5)]),
                model_state: ModelState::Unloaded,
            }));
        append(lab, &mut state, Some("g1"), EventBody::CandidateProposed(
            harness_core::event::CandidateProposed {
                id: "c1".into(), commit: "1111111222233334444".into(), parent: None, revises: None,
            }));
        append(lab, &mut state, Some("g1"), EventBody::CandidateMeasured(
            harness_core::event::CandidateMeasured {
                id: "c1".into(), metrics: vec![metric(8.0)], gate: GateResult::default(),
                baseline_epoch: 0, failed_checks: vec![],
            }));
        append(lab, &mut state, Some("g1"), EventBody::CandidateVerdict(
            harness_core::event::CandidateVerdict { id: "c1".into(), verdict: harness_core::state::Verdict::Keep }));
        append(lab, &mut state, Some("g1"), EventBody::WorkerUsage(
            harness_core::event::WorkerUsage { tokens_in: 1000, tokens_out: 200, context: 5000 }));
        append(lab, &mut state, Some("g1"), EventBody::ProposalRefused(
            harness_core::event::ProposalRefused { reason: "worker was silent".into() }));
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    #[test]
    fn lists_every_lab_and_folds_events() {
        let root = temp_root();
        let labs = root.join("labs");
        write_lab(&labs.join("alpha"));
        let dead = labs.join("dead");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join("start-failed.json"),
            r#"{"schemaVersion":1,"failedAt":"2026-12-22T00:00:00Z","reason":"timed out"}"#).unwrap();
        std::fs::create_dir_all(labs.join("fresh")).unwrap();
        let views = list_labs(&labs);
        let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "dead", "fresh"]);
        let alpha = views.iter().find(|view| view.name == "alpha").unwrap();
        assert_eq!(alpha.status, "open");
        assert_eq!(alpha.generation, "g1");
        assert_eq!(alpha.objective, "latency_ms lower");
        assert_eq!(alpha.baseline, "10");
        assert_eq!(alpha.frontier, "8");
        assert_eq!(alpha.candidate_total, 1);
        assert_eq!(alpha.tokens_in, 1000);
        assert_eq!(alpha.tokens_out, 200);
        assert_eq!(alpha.context, 5000);
        assert!(alpha.event_lines.iter().any(|line| line == "proposal_refused worker was silent"));
        let dead_view = views.iter().find(|view| view.name == "dead").unwrap();
        assert_eq!(dead_view.status, "dead");
        assert!(dead_view.info.iter().any(|line| line.contains("timed out")));
        let fresh_view = views.iter().find(|view| view.name == "fresh").unwrap();
        assert_eq!(fresh_view.status, "new");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn key_selection_effects_and_request_input() {
        let root = temp_root();
        let labs = root.join("labs");
        write_lab(&labs.join("alpha"));
        write_lab(&labs.join("beta"));
        let mut app = App::new(&labs, &root);
        assert_eq!(app.selected(), Some(0));
        assert_eq!(app.selected_lab().as_deref(), Some("alpha"));
        assert_eq!(app.key(key(KeyCode::Down)), Effect::None);
        assert_eq!(app.selected_lab().as_deref(), Some("beta"));
        assert_eq!(app.key(key(KeyCode::Up)), Effect::None);
        assert_eq!(app.key(key(KeyCode::Char('q'))), Effect::Quit);
        assert_eq!(app.key(key(KeyCode::Char('Z'))), Effect::None);
        assert_eq!(app.key(key(KeyCode::Char('p'))), Effect::Promote("alpha".into()));
        assert_eq!(app.key(key(KeyCode::Char('c'))), Effect::Close("alpha".into()));
        assert_eq!(app.key(key(KeyCode::Char('n'))), Effect::None);
        for ch in ['f', 'i', 'x'] {
            assert_eq!(app.key(key(KeyCode::Char(ch))), Effect::None);
        }
        assert_eq!(app.key(key(KeyCode::Enter)), Effect::Request("fix".into()));
        assert_eq!(app.key(key(KeyCode::Char('n'))), Effect::None);
        assert_eq!(app.key(key(KeyCode::Esc)), Effect::None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn render_shows_rows_detail_and_footer() {
        let root = temp_root();
        let labs = root.join("labs");
        write_lab(&labs.join("alpha"));
        std::fs::create_dir_all(labs.join("control")).unwrap();
        std::fs::write(labs.join("control").join("task.md"), "# Goal line\n\nbody\n").unwrap();
        let mut app = App::new(&labs, &root);
        let mut terminal = Terminal::new(TestBackend::new(160, 40)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut text = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                if let Some(cell) = buffer.cell((x, y)) {
                    text.push_str(cell.symbol());
                }
            }
            text.push('\n');
        }
        assert!(text.contains("alpha"));
        assert!(text.contains("c1"));
        assert!(text.contains("Goal line"));
        assert!(text.contains("latency_ms"));
        let footer: String = text.lines().rev().take(2).collect::<Vec<_>>().join("\n");
        for token in ["q", "r", "n", "p", "c"] {
            assert!(footer.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == token));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reload_picks_up_new_events_and_labs() {
        let root = temp_root();
        let labs = root.join("labs");
        write_lab(&labs.join("alpha"));
        let mut app = App::new(&labs, &root);
        assert_eq!(list_labs(&labs).len(), 1);
        let mut state = Lab::new(labs.join("alpha")).state().unwrap();
        append(&labs.join("alpha"), &mut state, Some("g1"), EventBody::WorkerUsage(
            harness_core::event::WorkerUsage { tokens_in: 400, tokens_out: 600, context: 9000 }));
        std::fs::create_dir_all(labs.join("zeta")).unwrap();
        app.reload();
        assert_eq!(app.labs.len(), 2);
        assert_eq!(app.labs[0].tokens_in, 1400);
        assert_eq!(app.labs[0].tokens_out, 800);
        assert_eq!(app.labs[0].context, 14000);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn perform_none_and_quit_are_noops() {
        let root = temp_root();
        assert!(perform(&Effect::None, &root, &root).is_ok());
        assert!(perform(&Effect::Quit, &root, &root).is_ok());
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn lab_subject_reads_the_recorded_path_and_promote_requires_it() {
        let root = temp_root();
        let labs = root.join(".harness").join("labs");
        let lab = labs.join("alpha");
        std::fs::create_dir_all(&lab).unwrap();
        let error = perform(&Effect::Promote("alpha".into()), &labs, root.join("repo").as_path())
            .unwrap_err();
        assert!(error.to_string().contains("subject"), "{error}");
        let subject = root.join("repo");
        std::fs::write(lab.join("subject"), format!("{}\n", subject.display())).unwrap();
        assert_eq!(lab_subject(&lab), Some(subject));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn record_request_writes_the_request_under_the_harness_requests() {
        let root = temp_root();
        let labs = root.join(".harness").join("labs");
        std::fs::create_dir_all(&labs).unwrap();
        let path = record_request(&labs, "fix the thing").unwrap();
        assert_eq!(path.parent().unwrap(), root.join(".harness").join("requests"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fix the thing");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lab_subject_ignores_empty_records_and_requests_get_distinct_paths() {
        let root = temp_root();
        let labs = root.join(".harness").join("labs");
        let lab = labs.join("alpha");
        std::fs::create_dir_all(&lab).unwrap();
        std::fs::write(lab.join("subject"), "   \n").unwrap();
        assert_eq!(lab_subject(&lab), None);
        let first = record_request(&labs, "one").unwrap();
        let second = record_request(&labs, "two").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "two");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn event_lines_are_summarized() {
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
        assert_eq!(event_line(&event(EventBody::InstructionCorrected(
            harness_core::event::InstructionCorrected { grounds: "上限が狭い".into(), request: "上限を 18 にしてよい".into() }))),
            "instruction_corrected 上限を 18 にしてよい");
    }
}
