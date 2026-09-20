//! Commit creation via `git2`.

use anyhow::{Context, Result};
use git2::Repository;
use std::path::Path;

/// Create a commit from the current index.
///
/// Returns the new commit id as a short string. Fails when the title is
/// empty or when nothing is staged.
pub fn create_commit(repo_path: &Path, title: &str, body: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(crate::git::GitError::EmptyTitle.into());
    }

    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let mut index = repo.index().context("failed to read git index")?;
    if index.is_empty() {
        // The index may be non-empty but identical to HEAD; verify below.
    }
    let tree_id = index.write_tree().context("failed to write index tree")?;
    let tree = repo
        .find_tree(tree_id)
        .context("failed to resolve index tree")?;

    // Refuse empty commits: compare against HEAD when it exists.
    if let Ok(head) = repo.head()
        && let Some(head_oid) = head.target()
        && let Ok(head_commit) = repo.find_commit(head_oid)
        && head_commit.tree_id() == tree_id
    {
        return Err(crate::git::GitError::NothingStaged.into());
    }
    if repo.head().is_err() && index.is_empty() {
        return Err(crate::git::GitError::NothingStaged.into());
    }

    let signature = repo
        .signature()
        .or_else(|_| git2::Signature::now("FGCommit User", "fgcommit@localhost"))
        .context("failed to build commit signature")?;

    let message = if body.trim().is_empty() {
        title.to_string()
    } else {
        format!("{}\n\n{}", title, body.trim())
    };

    let parents: Vec<git2::Commit<'_>> = match repo.head() {
        Ok(head) => match head.target() {
            Some(oid) => match repo.find_commit(oid) {
                Ok(commit) => vec![commit],
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        },
        Err(_) => Vec::new(),
    };
    let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();

    let oid = repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            &message,
            &tree,
            &parent_refs,
        )
        .context("failed to create commit")?;

    Ok(oid.to_string())
}
