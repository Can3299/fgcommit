//! Stage / unstage operations via `git2`.

use anyhow::{Context, Result};
use git2::Repository;
use std::path::Path;

use crate::git::FileStatus;

/// Remove a path from the index, treating a missing entry as success.
fn remove_index_path(index: &mut git2::Index, rel_path: &Path) -> Result<()> {
    match index.remove_path(rel_path) {
        Ok(()) => Ok(()),
        Err(err) if err.code() == git2::ErrorCode::NotFound => Ok(()),
        Err(err) => Err(anyhow::anyhow!(
            "failed to remove {} from the index: {}",
            rel_path.display(),
            err.message()
        )),
    }
}

/// Stage a single repository-relative path.
///
/// Use [`stage_status`] for entries returned by [`crate::git::load_status`]:
/// renames need both the old and the new path so the deletion and addition
/// are recorded together.
#[allow(dead_code)] // Path-only convenience kept for non-rename and test callers.
pub fn stage_file(repo_path: &Path, rel_path: &Path) -> Result<()> {
    stage_paths(repo_path, rel_path, rel_path)
}

/// Stage the working-tree side of one change-list entry.
///
/// For a rename this removes the old index entry and adds the new working-tree
/// file, so the resulting index records the rename as a deletion plus an
/// addition and a later commit contains the new path.
pub fn stage_status(repo_path: &Path, file: &FileStatus) -> Result<()> {
    let (old_path, new_path) = file.stage_paths();
    stage_paths(repo_path, old_path, new_path)
}

fn stage_paths(repo_path: &Path, old_path: &Path, new_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let mut index = repo.index().context("failed to read git index")?;

    // A rename leaves the old path in the index until staging removes it.
    if old_path != new_path {
        remove_index_path(&mut index, old_path)
            .with_context(|| format!("failed to stage {}", old_path.display()))?;
    }

    crate::git::validate_rel_path(new_path)?;
    let joined = repo_path.join(new_path);
    // Containment-checked resolution when the parent exists (a
    // symlinked parent escaping the repo is rejected); a missing
    // parent means the file was deleted with its directory.
    let absolute = match joined.parent() {
        Some(parent) if parent.exists() => crate::git::resolve_inside_repo(repo_path, new_path)?,
        _ => joined,
    };
    if absolute.is_symlink() || absolute.is_file() {
        index
            .add_path(new_path)
            .with_context(|| format!("failed to stage {}", new_path.display()))?;
    } else {
        // The file was deleted from the workdir; record the deletion.
        remove_index_path(&mut index, new_path)
            .with_context(|| format!("failed to stage deletion of {}", new_path.display()))?;
    }
    index.write().context("failed to write git index")?;
    Ok(())
}

/// Unstage a single repository-relative path (reset the index entry to HEAD).
///
/// Use [`unstage_status`] for change-list entries so both sides of a rename
/// are reset.
#[allow(dead_code)] // Path-only convenience kept for non-rename and test callers.
pub fn unstage_file(repo_path: &Path, rel_path: &Path) -> Result<()> {
    unstage_paths(repo_path, rel_path, rel_path)
}

/// Unstage one change-list entry, restoring both sides of a rename.
pub fn unstage_status(repo_path: &Path, file: &FileStatus) -> Result<()> {
    let (old_path, new_path) = file.unstage_paths();
    unstage_paths(repo_path, old_path, new_path)
}

fn unstage_paths(repo_path: &Path, old_path: &Path, new_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let mut paths: Vec<&Path> = vec![old_path];
    if new_path != old_path {
        paths.push(new_path);
    }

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
            repo.reset_default(Some(&object), paths)
                .with_context(|| format!("failed to unstage {}", new_path.display()))?;
            Ok(())
        }
        Err(_) => {
            // No HEAD yet: the file can only be an index addition, so drop it.
            let mut index = repo.index().context("failed to read git index")?;
            for path in paths {
                remove_index_path(&mut index, path)
                    .with_context(|| format!("failed to unstage {}", path.display()))?;
            }
            index.write().context("failed to write git index")?;
            Ok(())
        }
    }
}

/// Stage every file that currently has unstaged changes.
pub fn stage_all(repo_path: &Path, files: &[FileStatus]) -> Result<usize> {
    let mut staged = 0usize;
    for file in files.iter().filter(|file| file.unstaged) {
        stage_status(repo_path, file)?;
        staged += 1;
    }
    Ok(staged)
}

/// Unstage every file that currently has staged changes.
pub fn unstage_all(repo_path: &Path, files: &[FileStatus]) -> Result<usize> {
    let mut unstaged = 0usize;
    for file in files.iter().filter(|file| file.staged) {
        unstage_status(repo_path, file)?;
        unstaged += 1;
    }
    Ok(unstaged)
}
