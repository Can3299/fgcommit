//! Repository discovery, default path resolution and discard operations.

use anyhow::{Context, Result};
use git2::{Repository, build::CheckoutBuilder};
use std::path::{Path, PathBuf};

/// Resolve the repository to use at startup: the git repo containing the
/// current working directory. Falls back to the working directory itself so
/// the UI can show a friendly "not a repository" error.
pub fn default_repo_path() -> PathBuf {
    match std::env::current_dir() {
        Ok(cwd) => match discover_repo(&cwd) {
            Ok(repo) => repo,
            Err(_) => cwd,
        },
        Err(_) => PathBuf::from("."),
    }
}

/// Find the workdir of the repository containing `start`.
pub fn discover_repo(start: &Path) -> Result<PathBuf> {
    let repo = Repository::discover(start)
        .with_context(|| format!("no git repository found from {}", start.display()))?;
    let workdir = repo.workdir().map(Path::to_path_buf).or_else(|| {
        // Bare repositories have no workdir; use the repo path itself.
        Some(repo.path().to_path_buf())
    });
    match workdir {
        Some(dir) => Ok(dir),
        None => Err(anyhow::anyhow!("repository has no working directory")),
    }
}

/// Discard ALL changes in the repository (staged + unstaged + untracked).
///
/// Uses a forced checkout with untracked removal, which is the `git2`
/// equivalent of `git reset --hard HEAD && git clean -fd`.
pub fn discard_all_changes(repo_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let mut builder = CheckoutBuilder::new();
    builder.force().remove_untracked(true);

    repo.checkout_head(Some(&mut builder))
        .context("failed to discard changes (checkout HEAD)")?;

    // Reset the index to HEAD so staged changes are dropped as well.
    if let Ok(head) = repo.head()
        && let Some(oid) = head.target()
        && let Ok(object) = repo.find_object(oid, None)
    {
        repo.reset(&object, git2::ResetType::Hard, None)
            .context("failed to reset index to HEAD")?;
    }
    Ok(())
}
