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
    if is_clean(work)? {
        return Ok(None);
    }
    run(work, &["add", "--all"])?;
    run(work, &["commit", "--quiet", "--no-verify", "-m", message])?;
    Ok(Some(head(work)?))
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
}
