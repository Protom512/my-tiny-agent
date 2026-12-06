//! The worker job of `harness propose` (harness-design.md 10 I2): what the worker is told,
//! the supervised run, and what comes out of it.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use harness_core::result::Direction;
use harness_core::state::Candidate;
use harness_core::{Error, Result};
use serde::Serialize;

use crate::job::{Job, Limits};
use crate::oracle::read_all;
use crate::spec::ProposerSpec;

/// What the worker is told. A projection (harness-design.md 2.8): the oracle, the gate and the
/// acceptance tests are not part of it.
pub struct Projection<'a> {
    pub candidate: &'a str,
    pub work: &'a Path,
    pub metric: &'a str,
    pub direction: Direction,
    /// The objective metric of the current baseline epoch.
    pub baseline: f64,
    /// `scope.current`: where the worker may edit.
    pub scope: &'a [String],
    /// The `--task` file, verbatim.
    pub task: Option<&'a [u8]>,
    /// The generation's candidates so far, in proposal order.
    pub earlier: &'a [&'a Candidate],
    /// The candidate this one revises, when it does.
    pub revises: Option<&'a Candidate>,
}

/// The prompt: the required lines first, then each section that has content, in this order:
/// Task, Earlier candidates, Revision.
pub fn prompt(projection: &Projection) -> Vec<u8> {
    let p = projection;
    let header = format!(
        "# Candidate {id}\n\
         Work directory: {work}\n\
         Metric: {metric} ({direction} is better)\n\
         Baseline: {metric}={baseline}\n\
         You may edit only: {scope}\n\
         Do not run git; the harness commits for you.\n",
        id = p.candidate,
        work = p.work.display(),
        metric = p.metric,
        direction = word(p.direction),
        baseline = number(p.baseline),
        scope = p.scope.join(", "),
    );
    let mut prompt = header.into_bytes();
    if let Some(task) = p.task.filter(|task| !task.is_empty()) {
        section(&mut prompt, b"## Task");
        prompt.extend_from_slice(task);
        if !task.ends_with(b"\n") {
            prompt.push(b'\n');
        }
    }
    if !p.earlier.is_empty() {
        section(&mut prompt, b"## Earlier candidates");
        for candidate in p.earlier {
            let value = candidate
                .metrics
                .iter()
                .find(|metric| metric.name == p.metric)
                .map(|metric| number(metric.value))
                .unwrap_or_else(|| "-".to_string());
            let line = format!(
                "- {} {} {} {}={}\n",
                candidate.seq,
                candidate.id,
                word(candidate.status),
                p.metric,
                value,
            );
            prompt.extend_from_slice(line.as_bytes());
        }
    }
    if let Some(revised) = p.revises {
        section(&mut prompt, b"## Revision");
        let heading = format!("Revises: {}\nGate failures:\n", revised.id);
        prompt.extend_from_slice(heading.as_bytes());
        for failure in revised.gate.iter().flat_map(|gate| &gate.failures) {
            prompt.extend_from_slice(failure.as_bytes());
            prompt.push(b'\n');
        }
    }
    prompt
}

/// A blank line, then the heading: sections are separated from what precedes them.
fn section(prompt: &mut Vec<u8>, heading: &[u8]) {
    prompt.push(b'\n');
    prompt.extend_from_slice(heading);
    prompt.push(b'\n');
}

/// A number as the metrics write it (`100.0`, not `100`).
fn number(value: f64) -> String {
    serde_json::Value::from(value).to_string()
}

/// An enum as the state file spells it (`lower`, `keep`, `revise`).
fn word<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The worker's run, as the harness saw it.
#[derive(Debug)]
pub struct WorkerRun {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// How long processes the worker left behind may keep the output pipes open after it exited.
const PIPE_GRACE: Duration = Duration::from_secs(5);
/// How long terminating the job may take before the work tree is touched.
const EXIT_GRACE: Duration = Duration::from_secs(10);

/// Run `proposer.command` in `work` with the caller's environment plus `proposer.env`, and the
/// prompt on stdin. The process tree sits in a Job Object: `Limits::default()` memory, no limit
/// on the process count (a real worker runs `cargo build`), killed on timeout and when the
/// harness exits.
pub fn run(proposer: &ProposerSpec, work: &Path, prompt: &[u8]) -> Result<WorkerRun> {
    let (program, args) = proposer
        .command
        .split_first()
        .ok_or_else(|| Error::Runner("proposer.command is empty".into()))?;
    let limits = Limits {
        active_processes: 0,
        ..Limits::default()
    };
    let job = Job::create(limits)?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(work)
        .envs(&proposer.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = job.spawn(&mut command)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::Runner("worker stdin pipe missing".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Runner("worker stdout pipe missing".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::Runner("worker stderr pipe missing".into()))?;
    let readers_done = Arc::new(AtomicUsize::new(0));
    // The prompt goes in on a thread: a large one must not deadlock against the output pipes.
    // Dropping the handle at the end gives the worker EOF.
    let writer = {
        let prompt = prompt.to_vec();
        thread::spawn(move || stdin.write_all(&prompt))
    };
    let stdout_reader = spawn_reader(stdout, &readers_done);
    let stderr_reader = spawn_reader(stderr, &readers_done);

    let deadline = started + Duration::from_secs(proposer.timeout_sec);
    let (exit_code, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.code(), false);
        }
        if Instant::now() >= deadline {
            job.terminate();
            child.wait()?;
            job.wait_empty(EXIT_GRACE);
            break (None, true);
        }
        thread::sleep(Duration::from_millis(20));
    };
    // Children the worker left behind keep the pipes open; once it has exited they are orphans.
    let grace = Instant::now() + PIPE_GRACE;
    while readers_done.load(Ordering::SeqCst) < 2 && Instant::now() < grace {
        thread::sleep(Duration::from_millis(20));
    }
    if readers_done.load(Ordering::SeqCst) < 2 {
        job.terminate();
    }
    let stdout = stdout_reader
        .join()
        .map_err(|_| Error::Runner("stdout reader panicked".into()))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| Error::Runner("stderr reader panicked".into()))??;
    // A worker that exits without reading its prompt leaves the writer on a closed pipe.
    let _ = writer.join();
    Ok(WorkerRun {
        exit_code,
        timed_out,
        stdout,
        stderr,
    })
}

fn spawn_reader(
    pipe: impl std::io::Read + Send + 'static,
    readers_done: &Arc<AtomicUsize>,
) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
    let readers_done = Arc::clone(readers_done);
    thread::spawn(move || {
        let bytes = read_all(pipe);
        readers_done.fetch_add(1, Ordering::SeqCst);
        bytes
    })
}

/// The changed paths outside `universe`, sorted. Entries are literal file or directory paths:
/// a path is inside when it equals an entry or lies under `<entry>/`.
pub fn out_of_scope(changes: &[impl AsRef<str>], universe: &[String]) -> Vec<String> {
    let mut outside: Vec<String> = changes
        .iter()
        .map(|path| path.as_ref())
        .filter(|path| !universe.iter().any(|entry| inside(path, entry)))
        .map(str::to_string)
        .collect();
    outside.sort();
    outside
}

fn inside(path: &str, entry: &str) -> bool {
    let entry = entry.trim_end_matches('/');
    path == entry || path.strip_prefix(entry).is_some_and(|rest| rest.starts_with('/'))
}

/// The commit subject of the worker's candidate: the first non-empty line of its stdout,
/// trimmed and at most 72 characters; `candidate <id>` when stdout says nothing.
pub fn commit_subject(stdout: &[u8], candidate: &str) -> String {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().filter(|c| !c.is_control()).take(72).collect())
        .unwrap_or_else(|| format!("candidate {candidate}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::result::{GateResult, GateStatus, Metric};
    use harness_core::state::CandidateStatus;
    use std::fs;
    use uuid::Uuid;

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("harness-worker-{}", Uuid::new_v4()))
    }

    fn candidate(
        id: &str,
        seq: u32,
        status: CandidateStatus,
        ms: Option<f64>,
        failures: &[&str],
    ) -> Candidate {
        Candidate {
            id: id.into(),
            generation: "gen".into(),
            commit: "commit".into(),
            parent: None,
            revises: None,
            status,
            metrics: ms
                .map(|value| {
                    vec![Metric {
                        name: "ms".into(),
                        value,
                        unit: None,
                        direction: Direction::Lower,
                    }]
                })
                .unwrap_or_default(),
            gate: (!failures.is_empty()).then(|| GateResult {
                status: GateStatus::Fail,
                failures: failures.iter().map(|failure| failure.to_string()).collect(),
            }),
            baseline_epoch: Some(1),
            seq,
        }
    }

    #[test]
    fn prompt_has_the_required_lines_then_the_sections_with_content() {
        let work = Path::new(r"C:\labs\x\work");
        let first = candidate("cand-a", 1, CandidateStatus::Keep, Some(90.0), &[]);
        let second = candidate("cand-b", 2, CandidateStatus::Revise, None, &["broken marker present"]);
        let earlier = [&first, &second];
        let projection = Projection {
            candidate: "cand-c",
            work,
            metric: "ms",
            direction: Direction::Lower,
            baseline: 100.0,
            scope: &["src".to_string(), "Cargo.toml".to_string()],
            task: Some(b"Make it fast.\n"),
            earlier: &earlier,
            revises: Some(&second),
        };
        let prompt = String::from_utf8(prompt(&projection)).unwrap();
        assert_eq!(
            prompt,
            "# Candidate cand-c\n\
             Work directory: C:\\labs\\x\\work\n\
             Metric: ms (lower is better)\n\
             Baseline: ms=100.0\n\
             You may edit only: src, Cargo.toml\n\
             Do not run git; the harness commits for you.\n\
             \n\
             ## Task\n\
             Make it fast.\n\
             \n\
             ## Earlier candidates\n\
             - 1 cand-a keep ms=90.0\n\
             - 2 cand-b revise ms=-\n\
             \n\
             ## Revision\n\
             Revises: cand-b\n\
             Gate failures:\n\
             broken marker present\n"
        );
    }

    #[test]
    fn prompt_without_optional_parts_is_the_header_alone() {
        let projection = Projection {
            candidate: "cand-a",
            work: Path::new("/labs/x/work"),
            metric: "pass_rate",
            direction: Direction::Higher,
            baseline: 0.5,
            scope: &["src".to_string()],
            task: Some(b""),
            earlier: &[],
            revises: None,
        };
        assert_eq!(
            String::from_utf8(prompt(&projection)).unwrap(),
            "# Candidate cand-a\n\
             Work directory: /labs/x/work\n\
             Metric: pass_rate (higher is better)\n\
             Baseline: pass_rate=0.5\n\
             You may edit only: src\n\
             Do not run git; the harness commits for you.\n"
        );
    }

    #[test]
    fn out_of_scope_reports_every_offending_path_sorted() {
        let universe = [
            "src".to_string(),
            "docs".to_string(),
            "Cargo.toml".to_string(),
        ];
        let changes = [
            "src/a.rs",
            "src/deep/b.rs",
            "Cargo.toml",
            "docs/x/y.md",
            "notes.txt",
            "srcevil.rs",
            "srcx",
            "Cargo.lock",
        ];
        assert_eq!(
            out_of_scope(&changes, &universe),
            ["Cargo.lock", "notes.txt", "srcevil.rs", "srcx"]
        );
        assert!(out_of_scope(&changes[..4], &universe).is_empty());
    }

    #[test]
    fn commit_subject_is_the_first_non_empty_line_of_stdout() {
        assert_eq!(commit_subject(b"\n\n  Halve the lookup  \r\nmore\n", "cand-x"), "Halve the lookup");
        let long = format!("{}\ntrailer", "x".repeat(100));
        assert_eq!(commit_subject(long.as_bytes(), "cand-x"), "x".repeat(72));
        assert_eq!(commit_subject(b"", "cand-x"), "candidate cand-x");
        assert_eq!(commit_subject(b" \r\n", "cand-x"), "candidate cand-x");
    }

    fn stub(dir: &Path, script: &str) {
        let script = script.replace('\n', "\r\n");
        fs::write(dir.join("stub.cmd"), format!("@echo off\r\n{script}")).unwrap();
    }

    #[test]
    fn run_feeds_the_prompt_to_the_worker_and_keeps_its_output() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("prompt-copy.txt");
        stub(
            &dir,
            "findstr \"^\" > \"%WORKER_PROMPT_COPY%\"\necho %WORKER_MARK%\necho to stderr 1>&2\nexit /b 0\n",
        );
        let proposer = ProposerSpec {
            command: ["cmd", "/D", "/Q", "/C", "stub.cmd"]
                .iter()
                .map(|part| part.to_string())
                .collect(),
            timeout_sec: 30,
            env: [
                ("WORKER_MARK".to_string(), "halve ms".to_string()),
                ("WORKER_PROMPT_COPY".to_string(), copy.display().to_string()),
            ]
            .into_iter()
            .collect(),
        };
        let run = run(&proposer, &dir, b"line one\nline two\n").unwrap();
        assert_eq!(run.exit_code, Some(0));
        assert!(!run.timed_out);
        assert_eq!(run.stdout, b"halve ms\r\n");
        // `echo text 1>&2` keeps the space before the redirection.
        assert_eq!(run.stderr, b"to stderr \r\n");
        assert_eq!(
            String::from_utf8_lossy(&fs::read(&copy).unwrap()).replace("\r\n", "\n"),
            "line one\nline two\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn run_kills_the_job_on_timeout() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let proposer = ProposerSpec {
            command: ["cmd", "/D", "/Q", "/C", "ping -n 30 127.0.0.1 > nul"]
                .iter()
                .map(|part| part.to_string())
                .collect(),
            timeout_sec: 1,
            env: Default::default(),
        };
        let run = run(&proposer, &dir, b"prompt\n").unwrap();
        assert!(run.timed_out);
        assert_eq!(run.exit_code, None);
        fs::remove_dir_all(dir).unwrap();
    }
}
