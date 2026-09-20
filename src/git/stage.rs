//! Stage / unstage operations via `git2`.

use anyhow::{Context, Result};
use git2::Repository;
use std::path::Path;

/// Stage a single repository-relative path.
///
/// Handles added, modified and deleted files: paths that no longer exist on
/// disk are removed from the index instead of added.
pub fn stage_file(repo_path: &Path, rel_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let mut index = repo.index().context("failed to read git index")?;

    let absolute = repo_path.join(rel_path);
    if absolute.is_symlink() || absolute.is_file() {
        index
            .add_path(rel_path)
            .with_context(|| format!("failed to stage {}", rel_path.display()))?;
    } else {
        // The file was deleted from the workdir; record the deletion.
        index
            .remove_path(rel_path)
            .with_context(|| format!("failed to stage deletion of {}", rel_path.display()))?;
    }
    index.write().context("failed to write git index")?;
    Ok(())
}

/// Unstage a single repository-relative path (reset index entry to HEAD).
///
/// For repositories without any commit yet, unstaging an added file removes
/// it from the index.
pub fn unstage_file(repo_path: &Path, rel_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let path_str = match rel_path.to_str() {
        Some(s) => s.to_string(),
        None => {
            return Err(anyhow::anyhow!(
                "cannot unstage non-UTF8 path: {}",
                rel_path.display()
            ));
        }
    };

    match repo.head() {
        Ok(head) => {
            let head_oid = match head.target() {
                Some(oid) => oid,
                None => {
                    return Err(anyhow::anyhow!("HEAD has no target commit"));
                }
            };
            let object = repo
                .find_object(head_oid, None)
                .context("failed to resolve HEAD")?;
            repo.reset_default(Some(&object), [path_str.as_str()])
                .with_context(|| format!("failed to unstage {}", rel_path.display()))?;
            Ok(())
        }
        Err(_) => {
            // No HEAD yet: the file can only be an index addition, so drop it.
            let mut index = repo.index().context("failed to read git index")?;
            // Removing a path that is not in the index is not an error for us.
            match index.remove_path(rel_path) {
                Ok(()) => {}
                Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                Err(err) => {
                    return Err(anyhow::anyhow!(
                        "failed to unstage {}: {}",
                        rel_path.display(),
                        err.message()
                    ));
                }
            }
            index.write().context("failed to write git index")?;
            Ok(())
        }
    }
}

/// Stage every file that currently has unstaged changes.
pub fn stage_all(repo_path: &Path, files: &[crate::git::FileStatus]) -> Result<usize> {
    let mut staged = 0usize;
    for file in files.iter().filter(|f| f.unstaged) {
        stage_file(repo_path, &file.path)?;
        staged += 1;
    }
    Ok(staged)
}

/// Unstage every file that currently has staged changes.
pub fn unstage_all(repo_path: &Path, files: &[crate::git::FileStatus]) -> Result<usize> {
    let mut unstaged = 0usize;
    for file in files.iter().filter(|f| f.staged) {
        unstage_file(repo_path, &file.path)?;
        unstaged += 1;
    }
    Ok(unstaged)
}
