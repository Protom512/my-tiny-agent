//! Thin git CLI wrapper. The control plane keeps using git's own semantics.
//!
//! Only the disposable work tree is reset. The subject is changed exclusively by promotion.

use std::path::Path;
use std::process::Command;

use harness_core::{Error, Result};

pub fn run(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|error| Error::Runner(format!("git {}: {error}", args.join(" "))))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Runner(format!(
            "git {} failed ({}): {}",
            args.join(" "),
            output.status,
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn head(repo: &Path) -> Result<String> {
    run(repo, &["rev-parse", "HEAD"])
}

pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Runner(format!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// A clean work tree is required before committing a candidate or measuring a baseline.
pub fn is_clean(repo: &Path) -> Result<bool> {
    Ok(run(repo, &["status", "--porcelain"])?.is_empty())
}

/// Clone `subject` next to the lab, then detach at `commit`. Fails if the destination exists.
pub fn clone_at(subject: &Path, work: &Path, commit: &str) -> Result<()> {
    if work.exists() {
        return Err(Error::Runner(format!(
            "work tree already exists: {}",
            work.display()
        )));
    }
    let parent = work
        .parent()
        .ok_or_else(|| Error::Runner("work tree has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    let output = Command::new("git")
        .args(["clone", "--no-hardlinks", "--quiet"])
        .arg(subject)
        .arg(work)
        .output()?;
    if !output.status.success() {
        return Err(Error::Runner(format!(
            "git clone failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    run(work, &["checkout", "--quiet", "--detach", commit])?;
    Ok(())
}

/// Commit everything in the disposable work tree. Returns None when there is nothing to commit.
pub fn commit_all(work: &Path, message: &str) -> Result<Option<String>> {
    commit_all_with(work, message, &[])
}

/// Who commits in the work tree: the harness, never the worker (harness-design.md 8.6).
const HARNESS_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "harness"),
    ("GIT_AUTHOR_EMAIL", "harness@localhost"),
    ("GIT_COMMITTER_NAME", "harness"),
    ("GIT_COMMITTER_EMAIL", "harness@localhost"),
];

/// `commit_all` with the harness as author and committer, whatever the caller's git says
/// (configuration and environment included).
pub fn commit_all_as(work: &Path, message: &str) -> Result<Option<String>> {
    commit_all_with(work, message, &HARNESS_IDENTITY)
}

fn commit_all_with(work: &Path, message: &str, identity: &[(&str, &str)]) -> Result<Option<String>> {
    if is_clean(work)? {
        return Ok(None);
    }
    run(work, &["add", "--all"])?;
    let output = Command::new("git")
        .arg("-C")
        .arg(work)
        .envs(identity.iter().copied())
        .args(["commit", "--quiet", "--no-verify", "-m", message])
        .output()
        .map_err(|error| Error::Runner(format!("git commit: {error}")))?;
    if !output.status.success() {
        return Err(Error::Runner(format!(
            "git commit failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(Some(head(work)?))
}

/// Modified and untracked paths, not ignored, relative to the repository root with `/` separators.
/// Deleted files count. `-z` gives the paths raw: the porcelain format quotes unusual ones.
pub fn changes(repo: &Path) -> Result<Vec<String>> {
    let output = run(
        repo,
        &[
            "ls-files",
            "--modified",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    Ok(output
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// Drop every uncommitted change in the disposable work tree and leave it at `commit`:
/// tracked edits, staged changes and untracked files go, ignored files may stay.
pub fn discard_changes(work: &Path, commit: &str) -> Result<()> {
    // A file a dying process still holds makes `clean` fail or skip it; a moment later it is gone.
    let mut failure = Error::Runner("work tree is not clean".into());
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Untracked files first: one where `checkout` writes a file would block the checkout.
        if let Err(error) = run(work, &["clean", "--quiet", "--force", "-d"]) {
            failure = error;
            continue;
        }
        run(work, &["reset", "--hard", "--quiet"])?;
        run(work, &["checkout", "--quiet", "--detach", commit])?;
        if is_clean(work)? {
            return Ok(());
        }
        failure = Error::Runner(format!("work tree is not clean at {commit}"));
    }
    Err(failure)
}

/// Fetch a commit from the work clone into the subject without checking anything out.
pub fn fetch_from(subject: &Path, work: &Path, commit: &str) -> Result<()> {
    run(subject, &["fetch", "--quiet", "--no-tags", work.to_str().unwrap_or(""), commit])?;
    Ok(())
}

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
        assert_eq!(
            run(&work, &["log", "-1", "--format=%s"]).unwrap(),
            "halve ms"
        );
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
        let mut listed = changes(&work).unwrap();
        listed.sort();
        assert_eq!(listed, [".gitignore", "a.txt", "b.txt", "n.txt"]);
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
}
