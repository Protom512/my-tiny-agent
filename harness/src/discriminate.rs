use std::path::Path;
use harness_core::blob::BlobStore;
use harness_core::{Error, Result};
use crate::git;
use crate::measure::{self, GateOutcome};
use crate::spec::Spec;
const TEST_MARKERS: [&str; 4] = ["#[cfg(test)]", "mod tests", "#[test]", "fn test_"];
#[derive(Debug, Clone)]
pub enum FileOutcome { Discriminated, Undiscriminated, Skipped(String) }
#[derive(Debug, Clone)]
pub struct FileVerdict { pub path: String, pub outcome: FileOutcome }
#[derive(Debug, Default)]
pub struct Report { pub files: Vec<FileVerdict>, pub gate_runs: u32 }
impl Report {
    pub fn undiscriminated(&self) -> bool { self.files.iter().any(|file| matches!(file.outcome, FileOutcome::Undiscriminated)) }
    pub fn summary(&self) -> String {
        let parts: Vec<String> = self.files.iter().map(|file| match &file.outcome {
            FileOutcome::Discriminated => format!("{}: gate broke on the mutant", file.path),
            FileOutcome::Undiscriminated => format!("{}: gate survived the mutant", file.path),
            FileOutcome::Skipped(reason) => format!("{}: skipped ({reason})", file.path),
        }).collect();
        format!("{} gate runs; {}", self.gate_runs, parts.join("; ")) }
}
struct Hunk { body: Vec<String> }
impl Hunk {
    fn is_test(&self) -> bool { self.body.iter().skip(1).any(|line| {
        (line.starts_with('+') || line.starts_with('-'))
            && TEST_MARKERS.iter().any(|marker| line.contains(marker)) }) }
    fn is_inert(&self) -> bool { self.body.iter().skip(1).all(|line| {
        let Some(rest) = line.strip_prefix('+').or_else(|| line.strip_prefix('-'))
            else { return true };
        let stripped = rest.trim();
        stripped.is_empty() || stripped.starts_with("//") || stripped.starts_with("/*") }) }
}
struct FilePatch { path: String, header: Vec<String>, hunks: Vec<Hunk>, binary: bool, deletion: bool }
impl FilePatch {
    fn impl_hunks(&self) -> usize { self.hunks.iter().filter(|hunk| !hunk.is_test()).count() }
    fn render_impl(&self) -> String {
        let mut patch = self.header.clone();
        patch.extend(self.hunks.iter().filter(|hunk| !hunk.is_test()).flat_map(|hunk| hunk.body.iter().cloned()));
        patch.join("\n") + "\n" }
}
fn parse(diff: &str) -> Vec<FilePatch> {
    let mut files: Vec<FilePatch> = Vec::new();
    let mut current: Option<FilePatch> = None;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            if let Some(file) = current.take() { files.push(file); }
            let fallback = line.split(" b/").nth(1).unwrap_or("").to_string();
            current = Some(FilePatch { path: fallback, header: vec![line.to_string()], hunks: Vec::new(), binary: false, deletion: false });
            continue; }
        let Some(file) = current.as_mut() else { continue };
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            file.binary = true; continue; }
        if let Some(path) = line.strip_prefix("+++ b/") { file.path = path.to_string(); file.header.push(line.to_string()); continue; }
        if line.starts_with("--- /dev/null") { file.deletion = true; file.header.push(line.to_string()); continue; }
        if line.starts_with("@@ ") { file.hunks.push(Hunk { body: vec![line.to_string()] }); continue; }
        if let Some(hunk) = file.hunks.last_mut() { hunk.body.push(line.to_string()); }
        else { file.header.push(line.to_string()); } }
    if let Some(file) = current.take() { files.push(file); }
    files }
pub fn prove(spec: &Spec, work: &Path, blobs: &BlobStore, base: &str) -> Result<Report> {
    let diff = git::run(work, &["diff", "-U0", "--no-color", base, "HEAD"])?;
    let patches = parse(&diff);
    let mut targets: Vec<&FilePatch> = patches.iter()
        .filter(|file| !file.binary && file.impl_hunks() > 0).collect();
    targets.sort_by(|left, right| left.path.cmp(&right.path));
    if targets.iter().all(|file| file.hunks.iter().filter(|hunk| !hunk.is_test()).all(|hunk| hunk.is_inert())) {
        return Err(Error::Runner(
            "the candidate only moves comments or blank lines; no behavior can change".into())); }
    let mut report = Report::default();
    let budget = spec.discrimination.max_files as usize;
    let mut survivors = false;
    for (index, file) in targets.iter().enumerate() {
        if survivors || index >= budget {
            report.files.push(FileVerdict { path: file.path.clone(),
                outcome: FileOutcome::Skipped(if survivors {
                    "the gate was already left unbroken".into() } else { "beyond the file budget".into() }) });
            continue; }
        let (outcome, runs) = probe_file(spec, work, blobs, file);
        if matches!(outcome, FileOutcome::Undiscriminated) { survivors = true; }
        report.gate_runs += runs;
        report.files.push(FileVerdict { path: file.path.clone(), outcome }); }
    git::run(work, &["reset", "--quiet", "--hard", "HEAD"])?;
    Ok(report) }
fn probe_file(spec: &Spec, work: &Path, blobs: &BlobStore, file: &FilePatch) -> (FileOutcome, u32) {
    let patch_path = work.join(".git").join("discriminate.patch");
    if let Err(error) = std::fs::write(&patch_path, file.render_impl()) {
        return (FileOutcome::Skipped(format!("the probe patch could not be written: {error}")), 0); }
    if let Err(error) = git::run(work, &["apply", "--reverse", "--whitespace=nowarn", ".git/discriminate.patch"]) {
        return (FileOutcome::Skipped(format!("the reverse patch did not apply: {error}")), 0); }
    let outcome = match measure::gate_outcome(spec, work, blobs, None) {
        Ok(GateOutcome::Pass(..)) => (FileOutcome::Undiscriminated, 1),
        Ok(GateOutcome::Crash { reason, .. }) => {
            (FileOutcome::Skipped(format!("the gate crashed on the mutant: {reason}")), 1) }
        Ok(GateOutcome::Invalid { reason, .. }) => {
            (FileOutcome::Skipped(format!("the gate result is unusable on the mutant: {reason}")), 1) }
        Err(error) => (FileOutcome::Skipped(format!("the gate run failed: {error}")), 0), };
    restore(work, file, spec.generation.base_commit.as_str());
    outcome }
fn restore(work: &Path, file: &FilePatch, base: &str) {
    let _ = git::run(work, &["checkout", "--quiet", "--", &file.path]);
    if file.deletion { let _ = git::run(work, &["checkout", "--quiet", base, "--", &file.path]); }
    if file.deletion { let _ = std::fs::remove_file(work.join(&file.path)); } }
#[cfg(test)]
mod tests {
    use super::*;
    const SAMPLE: &str = "\
diff --git a/src/gate.rs b/src/gate.rs
index 1111111..2222222 100644
--- a/src/gate.rs
+++ b/src/gate.rs
@@ -10,2 +10,3 @@ fn decide() {
     let value = 1;
+    let guarded = value > 0;
@@ -40,3 +41,4 @@ fn other() {
-    assert!(plain());
+    #[test]
+    fn test_added() {}
diff --git a/src/tests.rs b/src/tests.rs
index 3333333..4444444 100644
--- a/src/tests.rs
+++ b/src/tests.rs
@@ -1,2 +1,3 @@
+mod tests {
+}
diff --git a/logo.png b/logo.png
index 5555555..6666666 100644
Binary files a/logo.png and b/logo.png differ
";
    #[test]
    fn parse_classifies_impl_test_and_binary_files() {
        let files = parse(SAMPLE);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path, "src/gate.rs");
        assert_eq!(files[0].impl_hunks(), 1);
        assert!(files[0].hunks[1].is_test());
        assert_eq!(files[1].path, "src/tests.rs");
        assert_eq!(files[1].impl_hunks(), 0);
        assert!(files[2].binary); }
    #[test]
    fn render_keeps_only_impl_hunks() {
        let files = parse(SAMPLE);
        let patch = files[0].render_impl();
        assert!(patch.contains("let guarded"));
        assert!(!patch.contains("test_added"));
        assert!(patch.starts_with("diff --git a/src/gate.rs")); }
    #[test]
    fn removal_of_test_lines_counts_as_test_hunk() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -5,2 +5,1 @@
-#[cfg(test)]
-mod tests {
";
        let files = parse(diff);
        assert_eq!(files[0].impl_hunks(), 0); }
    #[test]
    fn comment_only_candidates_are_inert() {
        let diff = "\
diff --git a/src/m.rs b/src/m.rs
--- a/src/m.rs
+++ b/src/m.rs
@@ -450,3 +450,1 @@
-    // 約 2 s 動く child を測る。
-    // 高負荷時に失敗することがあるため retry する。
";
        let files = parse(diff);
        let inert = files[0].hunks.iter().all(|hunk| hunk.is_inert());
        assert!(inert);
        let behavior = "\
diff --git a/src/m.rs b/src/m.rs
--- a/src/m.rs
+++ b/src/m.rs
@@ -450,2 +450,3 @@
+    let retry = 5;
";
        assert!(!parse(behavior)[0].hunks.iter().all(|hunk| hunk.is_inert())); }
    #[test]
    fn summary_reports_gate_survival() {
        let report = Report { files: vec![FileVerdict { path: "src/gate.rs".into(), outcome: FileOutcome::Undiscriminated }], gate_runs: 1 };
        assert!(report.undiscriminated());
        assert!(report.summary().contains("gate survived the mutant")); }
}
