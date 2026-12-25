use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use harness_core::result::Direction;
use harness_core::state::{Candidate, FailedCheck};
use harness_core::{Error, Result};
use serde::Serialize;
use crate::job::{Job, Limits};
use crate::spec::ProposerSpec;
pub struct Projection<'a> {
    pub candidate: &'a str,     pub work: &'a Path,     pub metric: &'a str,     pub direction: Direction,
    pub baseline: f64,    pub scope: &'a [String],    pub task: Option<&'a [u8]>,    pub earlier: &'a [&'a Candidate],    pub revises: Option<&'a Candidate>,    pub failed_checks: &'a [FailedCheck],
    pub started: &'a str,
    pub limit: &'a str,    pub subject_file: &'a Path, }
const INTERPRETATION_DISCLOSURE: &str = "## 解釈申告の義務\n\
\n\
提案を終える前に、work のルートに interpretation.json を書くこと。\n\
これは正しさの主張ではない。指示の空白をどう埋めたかの申告である。\n\
\n\
- assumptions: 作業の前提。前提が崩れた場合に無効になる成果物のパスを blast に添える。指示に明記された前提は書かない\n\
- decisions: 指示に書かれていなかったため判断で決めた箇所。decision / provenance / alternatives / whyNot を付ける。provenance は human-confirmed | ai-inferred | borrowed-convention。human-confirmed には根拠(ticket・承認・コミット)を ref に付ける。出自が曖昧なら ai-inferred\n\
- unresolved: 判断できず未解決のまま進めた箇所。未解決は減点ではない。隠すことが違反。未解決を理由に作業を止めない\n\
- objections: 仕様や gate 自体が誤っていると考える場合、勝手に逸脱せず反例とともに記す。異議は棄却されても記録に残る\n\
\n\
禁止:\n\
- 該当がなければ空配列でよい。空欄を埋めるための創作は違反\n\
- 推測や借用を human-confirmed と偽らない\n\
- 申告を gate や metric の言い訳に使えない(ハーネスは申告を判定に読まない)\n\
\n\
形式: assumptions + decisions + unresolved の合計 20 項目以内。各項目 1〜3 行。\n";
const FINAL_REPORT_DISCLOSURE: &str = "## 最終申告\n\
\n\
締切までに終わらない見込みのときは、締切が来るより前に work の直下へ final-report.json を書くこと。\n\
形式: {\"schemaVersion\": 1, \"spent\": \"使った時間の使途\", \"unfinished\": \"終わらなかった理由\"}\n\
申告はタイムアウト拒否の記録に spent と unfinished として残る。\n\
終わる見込みがあるなら書かない。申告のために作業を止めない。\n";
pub fn prompt(projection: &Projection) -> Vec<u8> { let p = projection;
    let header = format!( "# Candidate {id}\n\
         Work directory: {work}\n\
         Metric: {metric} ({direction} is better)\n\
         Baseline: {metric}={baseline}\n\
         Worker started at {started}.\n\
         Worker must stop by {limit}.\n\
         You may edit only: {scope}\n\
         Do not run git; the harness commits for you.\n\
         Commit subject: one Japanese sentence saying what changed\n\
         (例: 「epg example を examples/epg に追加する」)。結果報告・点数(12/12 など)・完了宣言は書かない。\n\
         Subject file: {subject_file}\n",
        id = p.candidate,         work = p.work.display(),         metric = p.metric,
        direction = word(p.direction),         baseline = number(p.baseline), scope = p.scope.join(", "),
        started = p.started,         limit = p.limit,         subject_file = p.subject_file.display(), );
    let mut prompt = header.into_bytes();
    if let Some(task) = p.task.filter(|task| !task.is_empty()) { section(&mut prompt, b"## Task");
        prompt.extend_from_slice(task);
        if !task.ends_with(b"\n") { prompt.push(b'\n'); } }
    if !p.earlier.is_empty() { section(&mut prompt, b"## Earlier candidates");
        for candidate in p.earlier { let value = candidate .metrics .iter() .find(|metric| metric.name == p.metric)
                .map(|metric| number(metric.value)) .unwrap_or_else(|| "-".to_string());
            let line = format!( "- {} {} {} {}={}\n",
                candidate.seq,                 candidate.id,                 word(candidate.status),
                p.metric,                 value,             );
            prompt.extend_from_slice(line.as_bytes()); } }
    if !p.failed_checks.is_empty() { section(&mut prompt, b"## Failed checks");
        for check in p.failed_checks { let line = format!("{} {}\n", check.name, check.reason);
            prompt.extend_from_slice(line.as_bytes()); } }
    if let Some(revised) = p.revises { section(&mut prompt, b"## Revision");
        let heading = format!("Revises: {}\nGate failures:\n", revised.id);
        prompt.extend_from_slice(heading.as_bytes());
        for failure in revised.gate.iter().flat_map(|gate| &gate.failures) {
            prompt.extend_from_slice(failure.as_bytes());
            prompt.push(b'\n'); } }
    prompt.push(b'\n');
    prompt.extend_from_slice(INTERPRETATION_DISCLOSURE.as_bytes());
    prompt.push(b'\n');
    prompt.extend_from_slice(FINAL_REPORT_DISCLOSURE.as_bytes());
    prompt }
fn section(prompt: &mut Vec<u8>, heading: &[u8]) { prompt.push(b'\n');
    prompt.extend_from_slice(heading);
    prompt.push(b'\n'); }
fn number(value: f64) -> String { serde_json::Value::from(value).to_string() }
pub(crate) fn word<T: Serialize>(value: T) -> String {
    serde_json::to_value(value).ok().and_then(|value| value.as_str().map(str::to_string)).unwrap_or_default() }
#[derive(Debug)]
pub struct WorkerRun {
    pub exit_code: Option<i32>,     pub timed_out: bool,     pub silent: Option<u64>,     pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,     pub session_dir: Option<std::path::PathBuf>, }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionUsage { pub tokens_in: u64,     pub tokens_out: u64,     pub context: u64, }
pub fn is_pi_command(program: &str) -> bool {
    program == "pi" || program.ends_with("pi-launcher.js") || program.ends_with("pi.exe") }
pub fn session_usage(dir: &std::path::Path, after: std::time::SystemTime) -> Option<SessionUsage> {
    let mut files: Vec<(std::path::PathBuf, std::time::SystemTime)> = std::fs::read_dir(dir).ok()?
        .filter_map(|entry| entry.ok()).map(|entry| entry.path())
        .filter(|path| path.extension().map_or(false, |ext| ext == "jsonl"))
        .filter_map(|path| path.metadata().ok().and_then(|meta| meta.modified().ok()).map(|modified| (path, modified)))
        .filter(|(_, modified)| *modified >= after).collect();
    if files.is_empty() { return None }
    files.sort_by_key(|(_, modified)| *modified);
    let mut usage = SessionUsage { tokens_in: 0, tokens_out: 0, context: 0 };
    let mut seen = false;
    for (path, _) in files { let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for line in text.lines() { let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            let Some(entry) = value.get("usage").filter(|entry| entry.is_object()) else { continue };
            let read = |field: &str| entry[field].as_u64().unwrap_or(0);
            usage.tokens_in += read("input");
            usage.tokens_out += read("output") + read("reasoning");
            usage.context = read("input") + read("cacheRead");
            seen = true; } }
    seen.then_some(usage) }
const PIPE_GRACE: Duration = Duration::from_secs(5);
const EXIT_GRACE: Duration = Duration::from_secs(10);
pub fn run(proposer: &ProposerSpec, work: &Path, prompt: &[u8]) -> Result<WorkerRun> { let (program, args) =
        proposer.command.split_first().ok_or_else(|| Error::Runner("proposer.command is empty".into()))?;
    let mut args = args.to_vec();
    let session_dir = if is_pi_command(program) { let dir = work.parent().map(|lab| lab.join("sessions"));
        if let Some(dir) = &dir { let _ = std::fs::create_dir_all(dir);
            args.retain(|arg| arg != "--no-session");
            args.push("--session-dir".into()); args.push(dir.to_string_lossy().into_owned()); }
        dir } else { None };
    let limits = Limits { active_processes: 0, ..Limits::default() };
    let job = Job::create(limits)?;
    let mut command = Command::new(program);
    command .args(args) .current_dir(work) .envs(&proposer.env)
        .env("TERM", "dumb") .env("CLICOLOR", "0") .env("CLICOLOR_FORCE", "0")
        .stdin(Stdio::piped()) .stdout(Stdio::piped()) .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = job.spawn(&mut command)?;
    let mut stdin = child.stdin.take().ok_or_else(|| Error::Runner("worker stdin pipe missing".into()))?;
    let stdout = child.stdout.take().ok_or_else(|| Error::Runner("worker stdout pipe missing".into()))?;
    let stderr = child.stderr.take().ok_or_else(|| Error::Runner("worker stderr pipe missing".into()))?;
    let last_byte = Arc::new(Mutex::new(Instant::now()));
    let writer = { let (sender, receiver) = mpsc::channel();
        let prompt = prompt.to_vec();
        thread::spawn(move || { let written = stdin.write_all(&prompt);
            let _ = sender.send(written); });
        receiver };
    let stdout_reader = spawn_reader(stdout, last_byte.clone());
    let stderr_reader = spawn_reader(stderr, last_byte.clone());
    let deadline = started + Duration::from_secs(proposer.timeout_sec);
    let mut silent = None;
    let (exit_code, timed_out) = loop { if let Some(status) = child.try_wait()? { break (status.code(), false); }
        if crate::interrupt::closed() { job.terminate();
            child.wait()?;
            job.wait_empty(EXIT_GRACE);
            return Err(Error::Runner("the generation was closed; the worker stops".into())); }
        let now = Instant::now();
        if now >= deadline { job.terminate();
            child.wait()?;
            job.wait_empty(EXIT_GRACE);
            break (None, true); }
        if proposer.hang_sec
            .is_some_and(|hang_sec| now.duration_since(*last_byte.lock().unwrap()) >= Duration::from_secs(hang_sec))
        { job.terminate();
            child.wait()?;
            job.wait_empty(EXIT_GRACE);
            silent = proposer.hang_sec;
            break (None, false); }
        thread::sleep(Duration::from_millis(20)); };
    if !job.wait_empty(PIPE_GRACE) { job.terminate();
        job.wait_empty(EXIT_GRACE); }
    let stdout = collect(stdout_reader, "stdout reader")?.unwrap_or_else(|| Ok(Vec::new()))?;
    let stderr = collect(stderr_reader, "stderr reader")?.unwrap_or_else(|| Ok(Vec::new()))?;
    let _ = collect(writer, "prompt writer");
    Ok(WorkerRun { exit_code, timed_out, silent, stdout, stderr, session_dir }) }
fn spawn_reader(     pipe: impl std::io::Read + Send + 'static,     last_byte: Arc<Mutex<Instant>>,
) -> mpsc::Receiver<std::io::Result<Vec<u8>>> { let (sender, receiver) = mpsc::channel();
    thread::spawn(move || { let mut source = pipe;
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 8192];
        let read = loop { match source.read(&mut chunk) { Ok(0) => break Ok(buffer),                 Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    *last_byte.lock().unwrap() = Instant::now(); }
                Err(error) => break Err(error),             } };
        let _ = sender.send(read); });
    receiver }
fn collect<T>(receiver: mpsc::Receiver<T>, what: &str) -> Result<Option<T>> { match receiver.recv_timeout(EXIT_GRACE) {
        Ok(value) => Ok(Some(value)),         Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::Runner(format!("{what} panicked"))), } }
pub fn out_of_scope(changes: &[impl AsRef<str>], universe: &[String]) -> Vec<String> {
    let mut outside: Vec<String> = changes .iter() .map(|path| path.as_ref())
        .filter(|path| *path != "interpretation.json")
        .filter(|path| !universe.iter().any(|entry| inside(path, entry))) .map(str::to_string) .collect();
    outside.sort();
    outside }
fn inside(path: &str, entry: &str) -> bool { let entry = entry.trim_end_matches('/');
    path == entry || path.strip_prefix(entry).is_some_and(|rest| rest.starts_with('/')) }
pub fn subject_from_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let first = text.lines().map(plain_line).find(|line| !line.is_empty())?;
    (first.chars().count() <= 72).then_some(first) }
pub fn commit_subject(stdout: &[u8], candidate: &str) -> String {
    let lines: Vec<String> = String::from_utf8_lossy(stdout).lines().map(plain_line).collect();
    lines
        .iter()
        .filter_map(|line| marked_subject(line))
        .last()
        .unwrap_or_else(|| {
            lines
                .iter()
                .find(|line| !line.is_empty() && line.chars().count() <= 72)
                .cloned()
                .unwrap_or_else(|| format!("candidate {candidate}"))
        })
}
pub fn diff_subject(work: &Path, parent: &str, stdout: &[u8], candidate: &str) -> String {
    let from_stdout = commit_subject(stdout, candidate);
    if crate::rules::check_subject(&from_stdout).is_ok() {
        return from_stdout;
    }
    let names = crate::git::run(work, &["diff", "--name-only", parent]).unwrap_or_default();
    let mut stems: Vec<String> = Vec::new();
    for line in names.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let file = line.replace('\\', "/");
        let stem = file.rsplit('/').next().unwrap_or(&file).trim_end_matches(".rs");
        if !stems.iter().any(|existing| existing == stem) {
            stems.push(stem.to_string());
        }
        if stems.len() == 2 {
            break;
        }
    }
    let joined = if stems.is_empty() { "複数ファイル".to_string() } else { stems.join(" と ") };
    format!("{joined} を変更する")
}
fn marked_subject(line: &str) -> Option<String> {
    let (head, rest) = line.split_at_checked("subject:".len())?;
    if !head.eq_ignore_ascii_case("subject:") {
        return None;
    }
    let subject = rest.trim();
    (!subject.is_empty() && subject.chars().count() <= 72).then(|| subject.to_string())
}
fn plain_line(line: &str) -> String {
    strip_ansi(line) .chars() .map(|c| if c.is_control() { ' ' } else { c }) .collect::<String>()
        .split_whitespace() .collect::<Vec<&str>>() .join(" ") }
fn strip_ansi(text: &str) -> String { let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() { if bytes[i] == 0x1b {
            i = csi_end(bytes, i).unwrap_or(i + 1);
            continue; }
        let ch = text[i..].chars().next().expect("index at a char boundary");
        out.push(ch);
        i += ch.len_utf8(); }
    out }
fn csi_end(bytes: &[u8], start: usize) -> Option<usize> { let mut i = start + 1;
    if bytes.get(i).copied() != Some(b'[') { return None; }
    i += 1;
    while bytes.get(i).copied().is_some_and(|c| c.is_ascii_digit() || c == b';' || c == b'?') { i += 1; }
    while bytes.get(i).copied().is_some_and(|c| (b' '..=b'/').contains(&c)) { i += 1; }
    bytes.get(i).copied().is_some_and(|c| (b'@'..=b'~').contains(&c)).then_some(i + 1) }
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
                    vec![Metric { name: "ms".into(), value, unit: None, direction: Direction::Lower }]
                })
                .unwrap_or_default(),
            gate: (!failures.is_empty()).then(|| GateResult {
                status: GateStatus::Fail,
                failures: failures.iter().map(|failure| failure.to_string()).collect(),
                checks: None,
            }),
            baseline_epoch: Some(1),
            seq,
            failed_checks: Vec::new(),
            review_notes: None,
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
            failed_checks: &[],
            started: "2026-12-13T07:10:11Z",
            limit: "2026-12-13T07:12:31Z",
            subject_file: Path::new(r"C:\labs\x\worker\cand-c\subject.txt"),
        };
        let prompt = String::from_utf8(prompt(&projection)).unwrap();
        assert_eq!(
            prompt,
            "# Candidate cand-c\n\
             Work directory: C:\\labs\\x\\work\n\
             Metric: ms (lower is better)\n\
             Baseline: ms=100.0\n\
             Worker started at 2026-12-13T07:10:11Z.\n\
             Worker must stop by 2026-12-13T07:12:31Z.\n\
             You may edit only: src, Cargo.toml\n\
             Do not run git; the harness commits for you.\n\
             Commit subject: one Japanese sentence saying what changed\n\
             (例: 「epg example を examples/epg に追加する」)。結果報告・点数(12/12 など)・完了宣言は書かない。\n\
             Subject file: C:\\labs\\x\\worker\\cand-c\\subject.txt\n\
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
             broken marker present\n\
             \n\
             ## 解釈申告の義務\n\
             \n\
             提案を終える前に、work のルートに interpretation.json を書くこと。\n\
             これは正しさの主張ではない。指示の空白をどう埋めたかの申告である。\n\
             \n\
             - assumptions: 作業の前提。前提が崩れた場合に無効になる成果物のパスを blast に添える。指示に明記された前提は書かない\n\
             - decisions: 指示に書かれていなかったため判断で決めた箇所。decision / provenance / alternatives / whyNot を付ける。provenance は human-confirmed | ai-inferred | borrowed-convention。human-confirmed には根拠(ticket・承認・コミット)を ref に付ける。出自が曖昧なら ai-inferred\n\
             - unresolved: 判断できず未解決のまま進めた箇所。未解決は減点ではない。隠すことが違反。未解決を理由に作業を止めない\n\
             - objections: 仕様や gate 自体が誤っていると考える場合、勝手に逸脱せず反例とともに記す。異議は棄却されても記録に残る\n\
             \n\
             禁止:\n\
             - 該当がなければ空配列でよい。空欄を埋めるための創作は違反\n\
             - 推測や借用を human-confirmed と偽らない\n\
             - 申告を gate や metric の言い訳に使えない(ハーネスは申告を判定に読まない)\n\
             \n\
             形式: assumptions + decisions + unresolved の合計 20 項目以内。各項目 1〜3 行。\n\
             \n\
             ## 最終申告\n\
             \n\
             締切までに終わらない見込みのときは、締切が来るより前に work の直下へ final-report.json を書くこと。\n\
             形式: {\"schemaVersion\": 1, \"spent\": \"使った時間の使途\", \"unfinished\": \"終わらなかった理由\"}\n\
             申告はタイムアウト拒否の記録に spent と unfinished として残る。\n\
             終わる見込みがあるなら書かない。申告のために作業を止めない。\n"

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
            failed_checks: &[],
            started: "2026-12-13T07:10:11Z",
            limit: "2026-12-13T07:12:31Z",
            subject_file: Path::new("/labs/x/worker/cand-a/subject.txt"),
        };
        assert_eq!(
            String::from_utf8(prompt(&projection)).unwrap(),
            "# Candidate cand-a\n\
             Work directory: /labs/x/work\n\
             Metric: pass_rate (higher is better)\n\
             Baseline: pass_rate=0.5\n\
             Worker started at 2026-12-13T07:10:11Z.\n\
             Worker must stop by 2026-12-13T07:12:31Z.\n\
             You may edit only: src\n\
             Do not run git; the harness commits for you.\n\
             Commit subject: one Japanese sentence saying what changed\n\
             (例: 「epg example を examples/epg に追加する」)。結果報告・点数(12/12 など)・完了宣言は書かない。\n\
             Subject file: /labs/x/worker/cand-a/subject.txt\n\
             \n\
             ## 解釈申告の義務\n\
             \n\
             提案を終える前に、work のルートに interpretation.json を書くこと。\n\
             これは正しさの主張ではない。指示の空白をどう埋めたかの申告である。\n\
             \n\
             - assumptions: 作業の前提。前提が崩れた場合に無効になる成果物のパスを blast に添える。指示に明記された前提は書かない\n\
             - decisions: 指示に書かれていなかったため判断で決めた箇所。decision / provenance / alternatives / whyNot を付ける。provenance は human-confirmed | ai-inferred | borrowed-convention。human-confirmed には根拠(ticket・承認・コミット)を ref に付ける。出自が曖昧なら ai-inferred\n\
             - unresolved: 判断できず未解決のまま進めた箇所。未解決は減点ではない。隠すことが違反。未解決を理由に作業を止めない\n\
             - objections: 仕様や gate 自体が誤っていると考える場合、勝手に逸脱せず反例とともに記す。異議は棄却されても記録に残る\n\
             \n\
             禁止:\n\
             - 該当がなければ空配列でよい。空欄を埋めるための創作は違反\n\
             - 推測や借用を human-confirmed と偽らない\n\
             - 申告を gate や metric の言い訳に使えない(ハーネスは申告を判定に読まない)\n\
             \n\
             形式: assumptions + decisions + unresolved の合計 20 項目以内。各項目 1〜3 行。\n\
             \n\
             ## 最終申告\n\
             \n\
             締切までに終わらない見込みのときは、締切が来るより前に work の直下へ final-report.json を書くこと。\n\
             形式: {\"schemaVersion\": 1, \"spent\": \"使った時間の使途\", \"unfinished\": \"終わらなかった理由\"}\n\
             申告はタイムアウト拒否の記録に spent と unfinished として残る。\n\
             終わる見込みがあるなら書かない。申告のために作業を止めない。\n"

        );

    }

    #[test]
    fn prompt_names_the_failed_checks_of_the_latest_measured_candidate() {
        let latest = candidate("cand-a", 1, CandidateStatus::RejectMetric, Some(90.0), &[]);
        let mut with_checks = latest.clone();
        with_checks.failed_checks = vec![
            FailedCheck { name: "check.two".into(), reason: "reason two".into() },
            FailedCheck { name: "check.one".into(), reason: "reason one".into() },
        ];
        let projection = Projection {
            candidate: "cand-c",
            work: Path::new("/labs/x/work"),
            metric: "ms",
            direction: Direction::Lower,
            baseline: 100.0,
            scope: &[],
            task: None,
            earlier: &[],
            revises: None,
            failed_checks: &with_checks.failed_checks,
            started: "2026-12-13T07:10:11Z",
            limit: "2026-12-13T07:12:31Z",
            subject_file: Path::new("/labs/x/worker/cand-c/subject.txt"),
        };
        assert_eq!(
            String::from_utf8(prompt(&projection)).unwrap(),
            "# Candidate cand-c\n\
             Work directory: /labs/x/work\n\
             Metric: ms (lower is better)\n\
             Baseline: ms=100.0\n\
             Worker started at 2026-12-13T07:10:11Z.\n\
             Worker must stop by 2026-12-13T07:12:31Z.\n\
             You may edit only: \n\
             Do not run git; the harness commits for you.\n\
             Commit subject: one Japanese sentence saying what changed\n\
             (例: 「epg example を examples/epg に追加する」)。結果報告・点数(12/12 など)・完了宣言は書かない。\n\
             Subject file: /labs/x/worker/cand-c/subject.txt\n\
             \n\
             ## Failed checks\n\
             check.two reason two\n\
             check.one reason one\n\
             \n\
             ## 解釈申告の義務\n\
             \n\
             提案を終える前に、work のルートに interpretation.json を書くこと。\n\
             これは正しさの主張ではない。指示の空白をどう埋めたかの申告である。\n\
             \n\
             - assumptions: 作業の前提。前提が崩れた場合に無効になる成果物のパスを blast に添える。指示に明記された前提は書かない\n\
             - decisions: 指示に書かれていなかったため判断で決めた箇所。decision / provenance / alternatives / whyNot を付ける。provenance は human-confirmed | ai-inferred | borrowed-convention。human-confirmed には根拠(ticket・承認・コミット)を ref に付ける。出自が曖昧なら ai-inferred\n\
             - unresolved: 判断できず未解決のまま進めた箇所。未解決は減点ではない。隠すことが違反。未解決を理由に作業を止めない\n\
             - objections: 仕様や gate 自体が誤っていると考える場合、勝手に逸脱せず反例とともに記す。異議は棄却されても記録に残る\n\
             \n\
             禁止:\n\
             - 該当がなければ空配列でよい。空欄を埋めるための創作は違反\n\
             - 推測や借用を human-confirmed と偽らない\n\
             - 申告を gate や metric の言い訳に使えない(ハーネスは申告を判定に読まない)\n\
             \n\
             形式: assumptions + decisions + unresolved の合計 20 項目以内。各項目 1〜3 行。\n\
             \n\
             ## 最終申告\n\
             \n\
             締切までに終わらない見込みのときは、締切が来るより前に work の直下へ final-report.json を書くこと。\n\
             形式: {\"schemaVersion\": 1, \"spent\": \"使った時間の使途\", \"unfinished\": \"終わらなかった理由\"}\n\
             申告はタイムアウト拒否の記録に spent と unfinished として残る。\n\
             終わる見込みがあるなら書かない。申告のために作業を止めない。\n"

        );

    }

    #[test]
    fn out_of_scope_reports_every_offending_path_sorted() {
        let universe = ["src".to_string(), "docs".to_string(), "Cargo.toml".to_string()];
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
        assert_eq!(out_of_scope(&changes, &universe), ["Cargo.lock", "notes.txt", "srcevil.rs", "srcx"]);
        assert!(out_of_scope(&changes[..4], &universe).is_empty());
        assert!(out_of_scope(&["interpretation.json"], &universe).is_empty());
    }

    #[test]
    fn commit_subject_skips_a_line_too_long_for_a_subject() {
        assert_eq!(commit_subject(b"\n\n  Halve the lookup  \r\nmore\n", "cand-x"), "Halve the lookup");
        let long = format!("{}\ntrailer", "x".repeat(100));
        assert_eq!(commit_subject(long.as_bytes(), "cand-x"), "trailer");
        let only_long = format!("{}\n{}", "x".repeat(100), "y".repeat(80));
        assert_eq!(commit_subject(only_long.as_bytes(), "cand-x"), "candidate cand-x");
        let cut = format!("{}\nnext", "x".repeat(72));
        assert_eq!(commit_subject(cut.as_bytes(), "cand-x"), "x".repeat(72));
        assert_eq!(commit_subject(b"", "cand-x"), "candidate cand-x");
        assert_eq!(commit_subject(b" \r\n", "cand-x"), "candidate cand-x");
    }

    #[test]
    fn the_subject_comes_from_the_file_the_prompt_names() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("subject.txt");
        fs::write(&file, "\x1b[31m halve \x1b[0m\tthe wait\x07\n\nsecond\n").unwrap();
        assert_eq!(subject_from_file(&file).as_deref(), Some("halve the wait"));
        let cut = format!("{}\nshort", "x".repeat(72));
        fs::write(&file, cut).unwrap();
        assert_eq!(subject_from_file(&file).as_deref(), Some("x".repeat(72).as_str()));
        fs::write(&file, format!("{}\nshorter", "y".repeat(73))).unwrap();
        assert_eq!(subject_from_file(&file), None);
        fs::write(&file, "\n\n").unwrap();
        assert_eq!(subject_from_file(&file), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn commit_subject_is_plain_text() {
        assert_eq!(commit_subject(b"\x1b[31m  halve \x1b[0m ms\x07\n", "cand-x"), "halve ms");
        assert_eq!(commit_subject(b"\x1b[7m\x1b[0m\nhalve ms\n", "cand-x"), "halve ms");
        assert_eq!(commit_subject(b"\x1b halve\x7f ms\n", "cand-x"), "halve ms");
    }

    #[test]
    fn commit_subject_comes_from_the_last_marked_line() {
        assert_eq!(commit_subject(b"status done\nSubject: halve the wait\n", "cand-x"), "halve the wait");
        assert_eq!(commit_subject(b"subject: first\nsubject: second\n", "cand-x"), "second");
        assert_eq!(commit_subject(b"SUBJECT: upper\nplain\n", "cand-x"), "upper");
        assert_eq!(commit_subject(b"Subject:\nmarked before\nsubject: named\n", "cand-x"), "named");
        assert_eq!(commit_subject(b"subject: named\nsubject:\n", "cand-x"), "named");
        let long = format!("subject: {}\nsubject: short", "x".repeat(80));
        assert_eq!(commit_subject(long.as_bytes(), "cand-x"), "short");
        assert_eq!(commit_subject(b"status\nno marker here\n", "cand-x"), "status");
        assert_eq!(commit_subject(b"subjectless: not a marker\n", "cand-x"), "subjectless: not a marker");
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
            command: ["cmd", "/D", "/Q", "/C", "stub.cmd"].iter().map(|part| part.to_string()).collect(),
            timeout_sec: 30,
            hang_sec: None,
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
            hang_sec: None,
            env: Default::default(),
        };
        let run = run(&proposer, &dir, b"prompt\n").unwrap();
        assert!(run.timed_out);
        assert_eq!(run.exit_code, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn session_usage_sums_usage_lines_after_the_marker() {
        let dir = std::env::temp_dir().join(format!("harness-sessions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.jsonl"), concat!(
            r#"{"type":"message_update","usage":{"input":10,"output":3,"reasoning":2,"cacheRead":100,"totalTokens":115}}"#,
            "\n",
            r#"{"type":"message_update","usage":{"input":5,"output":7,"reasoning":1,"cacheRead":120,"totalTokens":133}}"#,
            "\n",
            "{broken json\n",
            r#"{"type":"other"}"#,
            "\n")).unwrap();
        std::fs::write(dir.join("b.json"), "{}").unwrap();
        let fresh = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let usage = session_usage(&dir, fresh).unwrap();
        assert_eq!(usage.tokens_in, 15);
        assert_eq!(usage.tokens_out, 13);
        assert_eq!(usage.context, 125);
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        assert!(session_usage(&dir, future).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
