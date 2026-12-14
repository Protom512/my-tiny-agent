//! Thin git CLI wrapper. The control plane keeps using git's own semantics.
//!
//! Only the disposable work tree is reset. The subject is changed exclusively by promotion.
use std::path::Path;
use std::process::Command;
use harness_core::{Error, Result};
pub fn run(repo: &Path, args: &[&str]) -> Result<String> { run_env(repo, &[], args) }
fn run_env(repo: &Path, envs: &[(&str, &str)], args: &[&str]) -> Result<String> { let output = Command::new("git") .arg("-C")
        .arg(repo) .envs(envs.iter().copied()) .args(args) .output() .map_err(|error| Error::Runner(format!("git {}: {error}", args.join(" "))))?;
    if !output.status.success() { let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Runner(format!( "git {} failed ({}): {}", args.join(" "),
            output.status,             stderr.trim() ))); }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string()) }
pub fn head(repo: &Path) -> Result<String> { run(repo, &["rev-parse", "HEAD"]) }
pub fn require_repo_root(subject: &Path) -> Result<()> {
    let toplevel = run(subject, &["rev-parse", "--show-toplevel"])?;
    let same = match (std::fs::canonicalize(subject), std::fs::canonicalize(toplevel.trim())) {
        (Ok(subject_root), Ok(git_root)) => {
            subject_root.to_string_lossy().to_lowercase() == git_root.to_string_lossy().to_lowercase()
        }
        _ => false,
    };
    if !same { return Err(Error::Runner(format!(
        "{} is not the root of a git repository", subject.display() ))); }
    Ok(()) }
pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> { let output = Command::new("git")
        .arg("-C") .arg(repo) .args(["merge-base", "--is-ancestor", ancestor, descendant]) .output()?;
    match output.status.code() {
        Some(0) => Ok(true),         Some(1) => Ok(false),         _ => Err(Error::Runner(format!(
            "git merge-base failed: {}", String::from_utf8_lossy(&output.stderr).trim() ))),     } }
/// A clean work tree is required before committing a candidate or measuring a baseline.
pub fn is_clean(repo: &Path) -> Result<bool> { Ok(changes(repo)?.is_empty()) }
/// Clone `subject` next to the lab, then detach at `commit`. Fails if the destination exists.
pub fn clone_at(subject: &Path, work: &Path, commit: &str) -> Result<()> { if work.exists() {
        return Err(Error::Runner(format!("work tree already exists: {}", work.display()))); }
    let parent = work.parent().ok_or_else(|| Error::Runner("work tree has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    let output = Command::new("git").args(["clone", "--no-hardlinks", "--quiet"]).arg(subject).arg(work).output()?;
    if !output.status.success() { return Err(Error::Runner(format!( "git clone failed: {}",
            String::from_utf8_lossy(&output.stderr).trim() ))); }
    run(work, &["checkout", "--quiet", "--detach", commit])?;
    Ok(()) }
/// Commit everything in the disposable work tree. Returns None when there is nothing to commit.
pub fn commit_all(work: &Path, message: &str) -> Result<Option<String>> { commit_all_with(work, message, &[]) }
/// Who commits in the work tree: the harness, never the worker (harness-design.md 8.6).
const HARNESS_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "harness"), ("GIT_AUTHOR_EMAIL", "harness@localhost"), ("GIT_COMMITTER_NAME", "harness"),
    ("GIT_COMMITTER_EMAIL", "harness@localhost"), ];
/// `commit_all` with the harness as author and committer, whatever the caller's git says
/// (configuration and environment included).
pub fn commit_all_as(work: &Path, message: &str) -> Result<Option<String>> {
    commit_all_with(work, message, &HARNESS_IDENTITY) }
fn commit_all_with(work: &Path, message: &str, identity: &[(&str, &str)]) -> Result<Option<String>> {
    if is_clean(work)? { return Ok(None); }
    let _ = run(work, &["read-tree", "HEAD"]);
    run(work, &["add", "--all"])?;
    let output = Command::new("git") .arg("-C") .arg(work) .envs(identity.iter().copied())
        .args(["commit", "--quiet", "--no-verify", "-m", message]) .output()
        .map_err(|error| Error::Runner(format!("git commit: {error}")))?;
    if !output.status.success() { return Err(Error::Runner(format!( "git commit failed ({}): {}",
            output.status,             String::from_utf8_lossy(&output.stderr).trim() ))); }
    Ok(Some(head(work)?)) }
/// Everything in the work tree that differs from `HEAD` and is not ignored: tracked paths
/// that changed — modified, deleted or added to the index, staged or not — plus untracked
/// paths. The union, sorted, without duplicates, relative to the repository root with `/`
/// separators. `-z` gives the paths raw: the porcelain format quotes unusual ones.
pub fn changes(repo: &Path) -> Result<Vec<String>> {
    let mut listed = match tracked_changes(repo) { Ok(listed) => listed,
        Err(_) => { let mut listed = split_raw(&run(repo, &["diff", "--name-only", "-z", "HEAD"])?);
            listed.extend(split_raw(&run(repo, &["ls-files", "--others", "--exclude-standard", "-z"])?));
            listed } };
    listed.sort();
    listed.dedup();
    Ok(listed) }
fn tracked_changes(repo: &Path) -> Result<Vec<String>> {
    let temp = std::env::temp_dir().join(format!("harness-index-{}", uuid::Uuid::new_v4().simple()));
    let listed = (|| -> Result<Vec<String>> {
        let path = temp.to_str().ok_or_else(|| Error::Runner("temporary index path is not unicode".into()))?;
        let env = [("GIT_INDEX_FILE", path)];
        run_env(repo, &env, &["read-tree", "HEAD"])?;
        let mut listed = split_raw(&run_env(repo, &env, &["diff", "--name-only", "-z", "HEAD"])?);
        listed.extend(split_raw(&run_env(repo, &env, &["ls-files", "--others", "--exclude-standard", "-z"])?));
        Ok(listed) })();
    let _ = std::fs::remove_file(&temp);
    listed }
fn split_raw(raw: &str) -> Vec<String> {
    raw.split('\0') .filter(|path| !path.is_empty()) .map(str::to_string) .collect() }
pub fn tracked(repo: &Path) -> Result<Vec<String>> { Ok(run(repo, &["ls-files", "-z"])?
    .split('\0') .filter(|path| !path.is_empty()) .map(str::to_string) .collect()) }
/// Drop every uncommitted change in the disposable work tree and leave it at `commit`:
/// `reset --hard` moves HEAD back to `commit` (a worker may have committed) and resets the
/// tracked files, staged or not; `clean -ffd` removes untracked files and directories,
/// nested repositories included; ignored files may stay. No objects are written — the run
/// this undoes may have failed precisely because git cannot write.
pub fn discard_changes(work: &Path, commit: &str) -> Result<()> { run(work, &["reset", "--hard", "--quiet", commit])?;
    let _ = run(work, &["read-tree", commit]);
    let _ = run(work, &["checkout-index", "--quiet", "--force", "--all"]);
    // The first pass still sees the rules the worker wrote: a `.gitignore` it left behind can
    // hide its own files from this one pass. One more pass, never more than two.
    run(work, &["clean", "--quiet", "--force", "-ffd"])?;
    if !is_clean(work)? { run(work, &["clean", "--quiet", "--force", "-ffd"])?; }
    Ok(()) }
/// The repository files a worker can reach from inside the work tree (harness-design.md 8.6):
/// the bytes of `.git/config` and `.git/info/exclude`, and of every regular file directly in
/// `.git/hooks`. `None` is a file the worker deleted. Other files under `.git` are a known
/// gap, not this snapshot's business.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSnapshot { config: Option<Vec<u8>>,     exclude: Option<Vec<u8>>,     hooks: Vec<(String, Vec<u8>)>, }
/// The work tree's repository as it is before the worker runs.
pub fn snapshot_repo(work: &Path) -> Result<RepoSnapshot> { let git = work.join(".git");
    let config = read_optional(&git.join("config"))?;
    let exclude = read_optional(&git.join("info").join("exclude"))?;
    let mut hooks = Vec::new();
    let read = match std::fs::read_dir(git.join("hooks")) {
        Ok(read) => read,         Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RepoSnapshot { config, exclude, hooks }); }
        Err(error) => return Err(error.into()),     };
    for entry in read { let entry = entry?;
        // Only regular files count; a symlink or a directory is not part of the comparison.
        if entry.file_type()?.is_file() {
            hooks.push((entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path())?)); } }
    hooks.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(RepoSnapshot { config, exclude, hooks }) }
/// The bytes of a file that may be gone.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> { match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)), Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),     } }
/// Put the repository files back the way `snapshot_repo` saw them: rewrite what changed or
/// went missing, delete what was added. Files already as snapshotted are left untouched.
pub fn restore_repo(work: &Path, snapshot: &RepoSnapshot) -> Result<()> { let git = work.join(".git");
    write_back(&git.join("config"), snapshot.config.as_deref())?;
    write_back(&git.join("info").join("exclude"), snapshot.exclude.as_deref())?;
    for (name, bytes) in &snapshot.hooks { write_back(&git.join("hooks").join(name), Some(bytes))?; }
    let read = match std::fs::read_dir(git.join("hooks")) {
        Ok(read) => read,         Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),     };
    for entry in read { let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_file() && !snapshot.hooks.iter().any(|(kept, _)| *kept == name) {
            std::fs::remove_file(entry.path())?; } }
    Ok(()) }
/// Write `bytes` back to `path`, or delete the file when there are none — what was snapshotted
/// as absent must not be there. A file already as it should be is left untouched.
fn write_back(path: &Path, bytes: Option<&[u8]>) -> Result<()> { match bytes { Some(bytes) => {
            if std::fs::read(path).is_ok_and(|current| current == bytes) { return Ok(()); }
            if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
            std::fs::write(path, bytes)?;
            Ok(()) }
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()), Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),         },     } }
/// Fetch a commit from the work clone into the subject without checking anything out.
pub fn fetch_from(subject: &Path, work: &Path, commit: &str) -> Result<()> {
    run(subject, &["fetch", "--quiet", "--no-tags", work.to_str().unwrap_or(""), commit])?;
    Ok(()) }
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("harness-git-{}", Uuid::new_v4()))
    }

    fn repo_with_commit() -> (std::path::PathBuf, String) {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "--quiet"]).unwrap();
        run(&dir, &["config", "user.email", "harness@example.invalid"]).unwrap();
        run(&dir, &["config", "user.name", "harness"]).unwrap();
        fs::write(dir.join("a.txt"), "one").unwrap();
        run(&dir, &["add", "a.txt"]).unwrap();
        run(&dir, &["commit", "--quiet", "-m", "base"]).unwrap();
        let head = head(&dir).unwrap();
        (dir, head)
    }

    #[test]
    fn clone_detaches_at_base_and_commits_changes() {
        let (subject, base) = repo_with_commit();
        let work = temp_dir();
        clone_at(&subject, &work, &base).unwrap();
        assert_eq!(head(&work).unwrap(), base);
        fs::write(work.join("a.txt"), "two").unwrap();
        let candidate = commit_all(&work, "candidate").unwrap().unwrap();
        assert_ne!(candidate, base);
        assert!(is_ancestor(&work, &base, &candidate).unwrap());
        assert!(is_clean(&work).unwrap());
        fs::remove_dir_all(subject).unwrap();
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn clean_tree_commits_nothing() {
        let (subject, base) = repo_with_commit();
        let work = temp_dir();
        clone_at(&subject, &work, &base).unwrap();
        assert_eq!(commit_all(&work, "empty").unwrap(), None);
        fs::remove_dir_all(subject).unwrap();
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn commit_all_as_signs_as_the_harness() {
        let (subject, base) = repo_with_commit();
        let work = temp_dir();
        clone_at(&subject, &work, &base).unwrap();
        fs::write(work.join("a.txt"), "two").unwrap();
        let commit = commit_all_as(&work, "halve ms").unwrap().unwrap();
        let author = run(&work, &["log", "-1", "--format=%an <%ae>"]).unwrap();
        let committer = run(&work, &["log", "-1", "--format=%cn <%ce>"]).unwrap();
        assert_eq!(author, "harness <harness@localhost>");
        assert_eq!(committer, "harness <harness@localhost>");
        assert_eq!(run(&work, &["log", "-1", "--format=%s"]).unwrap(), "halve ms");
        assert_ne!(commit, base);
        fs::remove_dir_all(subject).unwrap();
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn changes_lists_modified_untracked_and_deleted_but_not_ignored() {
        let (subject, base) = repo_with_commit();
        let work = temp_dir();
        clone_at(&subject, &work, &base).unwrap();
        fs::write(work.join("b.txt"), "gone").unwrap();
        run(&work, &["add", "b.txt"]).unwrap();
        run(&work, &["commit", "--quiet", "-m", "b"]).unwrap();
        fs::write(work.join("a.txt"), "two").unwrap();
        fs::write(work.join(".gitignore"), "target/\n").unwrap();
        fs::remove_file(work.join("b.txt")).unwrap();
        fs::create_dir_all(work.join("target/x")).unwrap();
        fs::write(work.join("target/x/y"), "ignored").unwrap();
        fs::write(work.join("n.txt"), "new").unwrap();
        fs::write(work.join("staged.txt"), "staged").unwrap();
        run(&work, &["add", "staged.txt"]).unwrap();
        let mut listed = changes(&work).unwrap();
        listed.sort();
        assert_eq!(listed, [".gitignore", "a.txt", "b.txt", "n.txt", "staged.txt"]);
        fs::remove_dir_all(subject).unwrap();
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn discard_changes_leaves_the_tree_at_the_commit() {
        let (subject, base) = repo_with_commit();
        let work = temp_dir();
        clone_at(&subject, &work, &base).unwrap();
        fs::write(work.join("a.txt"), "edited").unwrap();
        fs::write(work.join("staged.txt"), "staged").unwrap();
        run(&work, &["add", "staged.txt"]).unwrap();
        run(&work, &["commit", "--quiet", "-m", "ahead"]).unwrap();
        fs::create_dir_all(work.join("new/dir")).unwrap();
        fs::write(work.join("new/dir/u.txt"), "untracked").unwrap();
        fs::write(work.join(".git/info/exclude"), "keep.me\n").unwrap();
        fs::write(work.join("keep.me"), "ignored").unwrap();
        discard_changes(&work, &base).unwrap();
        assert_eq!(head(&work).unwrap(), base);
        assert!(is_clean(&work).unwrap());
        assert!(!work.join("new").exists());
        assert!(!work.join("staged.txt").exists());
        assert_eq!(fs::read_to_string(work.join("a.txt")).unwrap(), "one");
        assert!(work.join("keep.me").exists());
        fs::remove_dir_all(subject).unwrap();
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn restore_repo_puts_the_configuration_files_back() {
        let (subject, base) = repo_with_commit();
        let work = temp_dir();
        clone_at(&subject, &work, &base).unwrap();
        fs::write(work.join(".git/info/exclude"), "keep.me\n").unwrap();
        fs::write(work.join(".git/hooks/probe.cmd"), "@echo off\r\n").unwrap();
        let snapshot = snapshot_repo(&work).unwrap();
        fs::write(work.join(".git/config"), "[core]\n\tbroken = true\n").unwrap();
        fs::remove_file(work.join(".git/info/exclude")).unwrap();
        fs::write(work.join(".git/hooks/probe.cmd"), "@echo sabotaged\r\n").unwrap();
        fs::write(work.join(".git/hooks/extra.cmd"), "@echo extra\r\n").unwrap();
        restore_repo(&work, &snapshot).unwrap();
        // The config parses again, and matches what was snapshotted byte for byte.
        let restored = snapshot_repo(&work).unwrap();
        assert_eq!(restored, snapshot);
        assert_eq!(fs::read_to_string(work.join(".git/info/exclude")).unwrap(), "keep.me\n");
        assert_eq!(fs::read_to_string(work.join(".git/hooks/probe.cmd")).unwrap(), "@echo off\r\n");
        assert!(!work.join(".git/hooks/extra.cmd").exists());
        fs::remove_dir_all(subject).unwrap();
        fs::remove_dir_all(work).unwrap();
    }
}
