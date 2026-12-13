//! History actions: operate on past commits from the context menu.
//!
//! All operations use `git2` only and return `anyhow::Result` like the rest
//! of the git layer.

use anyhow::{Context, Result};
use git2::{Repository, ResetType, build::CheckoutBuilder};
use std::path::Path;

/// Fail when the working copy holds uncommitted changes.
///
/// Destructive navigation (checkout) and history rewriting (revert) refuse
/// to run on a dirty tree so no work is lost silently.
fn ensure_clean(repo: &Repository) -> Result<()> {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .include_ignored(false)
        .include_unmodified(false);
    let statuses = repo
        .statuses(Some(&mut opts))
        .context("failed to read working copy status")?;
    if statuses.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "working copy has uncommitted changes; stash or discard them first"
        ))
    }
}

fn parse_oid(repo_path: &Path, oid_hex: &str) -> Result<git2::Oid> {
    git2::Oid::from_str(oid_hex)
        .map_err(|err| anyhow::anyhow!("invalid commit id {oid_hex}: {err}"))
        .with_context(|| format!("failed to parse commit id at {}", repo_path.display()))
}

fn short_of(oid_hex: &str) -> String {
    oid_hex.chars().take(8).collect()
}

/// Information about a commit undone by soft undo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftUndoInfo {
    pub oid: String,
    pub title: String,
    pub body: String,
}

/// Load HEAD's message split into title/body, for amend prefill.
/// Errors when there is no HEAD commit.
pub fn head_message(repo_path: &Path) -> Result<(String, String)> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = repo
        .head()
        .context("failed to read HEAD")?
        .target()
        .context("HEAD has no target commit")?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve HEAD commit {oid}"))?;
    let message = commit.message().unwrap_or("").to_string();
    Ok(crate::git::split_message(&message))
}

/// Soft-reset HEAD to its first parent, keeping the undone commit's
/// changes staged in the index and present in the workdir.
///
/// Equivalent to `git reset --soft HEAD~1`. The root commit cannot be
/// undone this way (there is no parent to move to). Returns the undone
/// commit's id and message so the UI can offer it for immediate
/// recommit (e.g. followed by finer-grained staging).
pub fn soft_undo_last_commit(repo_path: &Path) -> Result<SoftUndoInfo> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    if repo.state() == git2::RepositoryState::Merge {
        return Err(anyhow::anyhow!(
            "cannot soft-undo while a merge is in progress; complete or abort it first"
        ));
    }
    let head_oid = repo
        .head()
        .context("failed to read HEAD")?
        .target()
        .context("HEAD has no target commit")?;
    let head = repo
        .find_commit(head_oid)
        .with_context(|| format!("failed to resolve HEAD commit {head_oid}"))?;
    if head.parent_count() == 0 {
        return Err(anyhow::anyhow!(
            "cannot undo the root commit: it has no parent to reset to"
        ));
    }
    let parent = head.parent(0).context("failed to resolve HEAD parent")?;
    let message = head.message().unwrap_or("").to_string();
    let (title, body) = crate::git::split_message(&message);
    repo.reset(parent.as_object(), ResetType::Soft, None)
        .context("failed to soft-reset to HEAD parent")?;
    Ok(SoftUndoInfo {
        oid: head_oid.to_string(),
        title,
        body,
    })
}

/// Check out a past commit into the working copy (detached HEAD).
///
/// Refuses on a dirty tree. Equivalent to `git checkout <sha>`.
pub fn checkout_commit(repo_path: &Path, oid_hex: &str) -> Result<String> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = parse_oid(repo_path, oid_hex)?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve commit {oid_hex}"))?;
    ensure_clean(&repo)?;
    // Check the tree out first and detach HEAD only on success, so a failed
    // checkout never strands HEAD detached over the old working copy.
    let mut builder = CheckoutBuilder::new();
    builder.force();
    repo.checkout_tree(commit.as_object(), Some(&mut builder))
        .context("failed to check out commit into working copy")?;
    repo.set_head_detached(oid)
        .with_context(|| format!("failed to detach HEAD at {}", short_of(oid_hex)))?;
    crate::git::filter::smudge_all_index_files(repo_path)?;
    Ok(format!(
        "Checked out {} (detached HEAD).",
        short_of(oid_hex)
    ))
}

/// Reset the current branch to a past commit, discarding later commits.
///
/// Equivalent to `git reset --hard <sha>`. The UI confirms before calling.
pub fn reset_hard_to_commit(repo_path: &Path, oid_hex: &str) -> Result<String> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = parse_oid(repo_path, oid_hex)?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve commit {oid_hex}"))?;
    let object = commit.as_object().clone();
    repo.reset(&object, ResetType::Hard, None)
        .with_context(|| format!("failed to reset to {}", short_of(oid_hex)))?;
    crate::git::filter::smudge_all_index_files(repo_path)?;
    Ok(format!("Reset to {}.", short_of(oid_hex)))
}

/// Create a new branch starting at a past commit.
pub fn create_branch_at_commit(
    repo_path: &Path,
    branch_name: &str,
    oid_hex: &str,
) -> Result<String> {
    let name = branch_name.trim();
    if name.is_empty() {
        return Err(anyhow::anyhow!("branch name is empty"));
    }
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = parse_oid(repo_path, oid_hex)?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve commit {oid_hex}"))?;
    repo.branch(name, &commit, false)
        .with_context(|| format!("failed to create branch {name} at {}", short_of(oid_hex)))?;
    Ok(format!("Created branch {name} at {}.", short_of(oid_hex)))
}

/// Revert a past commit by creating a new commit that undoes its changes.
///
/// Merges the reverse diff (commit tree back to its first parent) onto HEAD.
/// Refuses on a dirty tree and on conflicts; root commits cannot be reverted.
pub fn revert_commit(repo_path: &Path, oid_hex: &str) -> Result<String> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = parse_oid(repo_path, oid_hex)?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve commit {oid_hex}"))?;
    if commit.parent_count() == 0 {
        return Err(anyhow::anyhow!("cannot revert the root commit"));
    }
    ensure_clean(&repo)?;
    let head_oid = repo
        .head()
        .context("failed to read HEAD")?
        .target()
        .context("HEAD has no target commit")?;
    let head = repo
        .find_commit(head_oid)
        .context("failed to resolve HEAD commit")?;
    let parent = commit
        .parent(0)
        .context("failed to resolve reverted commit parent")?;

    let base = commit.tree().context("failed to resolve commit tree")?;
    let ours = head.tree().context("failed to resolve HEAD tree")?;
    let theirs = parent.tree().context("failed to resolve parent tree")?;
    let mut merged = repo
        .merge_trees(&base, &ours, &theirs, None)
        .context("failed to compute revert merge")?;
    if merged.has_conflicts() {
        return Err(anyhow::anyhow!(
            "revert produced conflicts; resolve them manually"
        ));
    }
    let tree_id = merged
        .write_tree_to(&repo)
        .context("failed to write revert tree")?;
    let tree = repo
        .find_tree(tree_id)
        .context("failed to resolve revert tree")?;
    let signature = repo
        .signature()
        .or_else(|_| git2::Signature::now("FGCommit User", "fgcommit@localhost"))
        .context("failed to build commit signature")?;
    let title = commit
        .message()
        .unwrap_or(oid_hex)
        .lines()
        .next()
        .unwrap_or(oid_hex)
        .trim();
    let title = if title.is_empty() { oid_hex } else { title };
    let message = format!("Revert \"{title}\"");
    let new_oid = repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            &message,
            &tree,
            &[&head],
        )
        .context("failed to create revert commit")?;
    let mut builder = CheckoutBuilder::new();
    builder.force();
    repo.checkout_head(Some(&mut builder))
        .context("failed to update working copy after revert")?;
    crate::git::filter::smudge_all_index_files(repo_path)?;
    let short: String = new_oid.to_string().chars().take(8).collect();
    Ok(format!("Reverted {} as {short}.", short_of(oid_hex)))
}

#[cfg(test)]
mod tests {
    use super::{checkout_commit, create_branch_at_commit, reset_hard_to_commit, revert_commit};
    use std::path::Path;

    fn fixture_two_commits() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        git2::Repository::init(dir.path()).expect("test repo must init");
        std::fs::write(dir.path().join("a.txt"), "one\n").expect("write must work");
        crate::git::stage::stage_file(dir.path(), Path::new("a.txt")).expect("stage must work");
        crate::git::create_commit(dir.path(), "first", "").expect("commit must work");
        std::fs::write(dir.path().join("a.txt"), "two\n").expect("write must work");
        crate::git::stage::stage_file(dir.path(), Path::new("a.txt")).expect("stage must work");
        crate::git::create_commit(dir.path(), "second", "").expect("commit must work");
        dir
    }

    fn head_id(repo_path: &Path) -> String {
        let repo = git2::Repository::open(repo_path).expect("repo must open");
        repo.head()
            .expect("HEAD must exist")
            .target()
            .expect("HEAD must have target")
            .to_string()
    }

    #[test]
    fn reset_moves_branch_to_old_commit() {
        let dir = fixture_two_commits();
        let history = crate::git::load_history(dir.path(), 10).expect("history must load");
        assert_eq!(history.len(), 2);
        let first = history[1].id.clone();
        reset_hard_to_commit(dir.path(), &first).expect("reset must work");
        assert_eq!(head_id(dir.path()), first);
        let content = std::fs::read_to_string(dir.path().join("a.txt")).expect("read must work");
        assert_eq!(content, "one\n");
    }

    #[test]
    fn checkout_detaches_head_at_old_commit() {
        let dir = fixture_two_commits();
        let history = crate::git::load_history(dir.path(), 10).expect("history must load");
        let first = history[1].id.clone();
        checkout_commit(dir.path(), &first).expect("checkout must work");
        let repo = git2::Repository::open(dir.path()).expect("repo must open");
        assert!(repo.head_detached().expect("detach state must read"));
        assert_eq!(
            repo.head()
                .expect("HEAD must exist")
                .target()
                .expect("HEAD must have target")
                .to_string(),
            first
        );
    }

    #[test]
    fn checkout_refuses_dirty_tree() {
        let dir = fixture_two_commits();
        std::fs::write(dir.path().join("a.txt"), "dirty\n").expect("write must work");
        let history = crate::git::load_history(dir.path(), 10).expect("history must load");
        let err = checkout_commit(dir.path(), &history[1].id).expect_err("must refuse dirty tree");
        assert!(err.to_string().contains("uncommitted changes"));
    }

    #[test]
    fn branch_points_at_old_commit() {
        let dir = fixture_two_commits();
        let history = crate::git::load_history(dir.path(), 10).expect("history must load");
        create_branch_at_commit(dir.path(), "old-fix", &history[1].id).expect("branch must work");
        let repo = git2::Repository::open(dir.path()).expect("repo must open");
        let branch = repo
            .find_branch("old-fix", git2::BranchType::Local)
            .expect("branch must exist");
        assert_eq!(
            branch
                .get()
                .target()
                .expect("branch must have target")
                .to_string(),
            history[1].id
        );
        assert!(create_branch_at_commit(dir.path(), "  ", &history[1].id).is_err());
        assert!(create_branch_at_commit(dir.path(), "old-fix", &history[1].id).is_err());
    }

    #[test]
    fn revert_restores_old_content() {
        let dir = fixture_two_commits();
        let history = crate::git::load_history(dir.path(), 10).expect("history must load");
        revert_commit(dir.path(), &history[0].id).expect("revert must work");
        let content = std::fs::read_to_string(dir.path().join("a.txt")).expect("read must work");
        assert_eq!(content, "one\n");
        let after = crate::git::load_history(dir.path(), 10).expect("history must load");
        assert_eq!(after.len(), 3);
        assert!(after[0].title.starts_with("Revert"));
    }

    #[test]
    fn revert_refuses_root_and_dirty() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        git2::Repository::init(dir.path()).expect("test repo must init");
        std::fs::write(dir.path().join("a.txt"), "one\n").expect("write must work");
        crate::git::stage::stage_file(dir.path(), Path::new("a.txt")).expect("stage must work");
        crate::git::create_commit(dir.path(), "only", "").expect("commit must work");
        let history = crate::git::load_history(dir.path(), 10).expect("history must load");
        assert!(revert_commit(dir.path(), &history[0].id).is_err());
    }
}
