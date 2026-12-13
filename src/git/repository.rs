//! Repository discovery, default path resolution and discard operations.

use anyhow::{Context, Result};
use git2::{Repository, build::CheckoutBuilder};
use std::path::{Path, PathBuf};

use crate::git::FileStatus;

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

    // Unborn HEAD (no commits yet): there is nothing to check out or reset
    // to, so `checkout_head` would always fail. Drop the whole index and
    // delete every changed/untracked workdir path instead.
    let has_head = repo.head().ok().and_then(|head| head.target()).is_some();
    if !has_head {
        let files = crate::git::load_status(repo_path)?;
        let mut index = repo.index().context("failed to read git index")?;
        index.clear().context("failed to clear git index")?;
        index.write().context("failed to write git index")?;
        let mut deleted: Vec<&Path> = Vec::new();
        for file in &files {
            for candidate in [Some(file.path.as_path()), file.old_path()] {
                if let Some(path) = candidate
                    && !deleted.contains(&path)
                {
                    deleted.push(path);
                    delete_workdir_path(repo_path, path)?;
                }
            }
        }
        return Ok(());
    }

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

/// Discard the changes of a single repository-relative pathspec.
///
/// Use [`discard_status`] for entries returned by [`crate::git::load_status`]:
/// a rename needs its old and new paths so the old file is restored and the
/// new one is removed.
#[allow(dead_code)] // Path-only convenience kept for non-rename and test callers.
pub fn discard_file(repo_path: &Path, rel_path: &Path) -> Result<()> {
    discard_paths(repo_path, rel_path, &[rel_path])
}

/// Discard every side of one change-list entry.
///
/// For a rename this resets the old and new index entries to HEAD, deletes
/// working-tree paths that are absent from HEAD, and restores the old path.
/// Modified, deleted and newly added files keep the same semantics as
/// [`discard_file`].
pub fn discard_status(repo_path: &Path, file: &FileStatus) -> Result<()> {
    let head_path = file
        .index_change
        .as_ref()
        .map(|change| change.old_path.as_path())
        .or_else(|| {
            file.workdir_change
                .as_ref()
                .map(|change| change.old_path.as_path())
        })
        .unwrap_or(file.path.as_path());

    let mut paths: Vec<&Path> = vec![head_path];
    for path in [
        file.index_change
            .as_ref()
            .map(|change| change.new_path.as_path()),
        file.workdir_change
            .as_ref()
            .map(|change| change.new_path.as_path()),
        Some(file.path.as_path()),
    ]
    .into_iter()
    .flatten()
    {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    discard_paths(repo_path, head_path, &paths)
}

fn discard_paths(repo_path: &Path, head_path: &Path, paths: &[&Path]) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    // Resolve HEAD once; `None` means the repository has no commit yet.
    let head_object = repo
        .head()
        .ok()
        .and_then(|head| head.target())
        .and_then(|oid| repo.find_object(oid, None).ok());
    let head_tree = head_object
        .as_ref()
        .and_then(|object| object.peel_to_tree().ok());
    let in_head = head_tree
        .as_ref()
        .is_some_and(|tree| tree.get_path(head_path).is_ok());

    if !in_head {
        // New file: drop any index entries, then delete the workdir files.
        let mut index = repo.index().context("failed to read git index")?;
        for path in paths {
            match index.remove_path(path) {
                Ok(()) => {}
                Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                Err(err) => {
                    return Err(anyhow::anyhow!(
                        "failed to discard {}: {}",
                        path.display(),
                        err.message()
                    ));
                }
            }
        }
        index.write().context("failed to write git index")?;
        for path in paths {
            delete_workdir_path(repo_path, path)?;
        }
        return Ok(());
    }

    // Tracked file: reset every endpoint to HEAD. This restores the old index
    // entry and drops index entries for the new rename path.
    let head_object = head_object.context("failed to resolve HEAD while discarding file")?;
    repo.reset_default(Some(&head_object), paths.iter().copied())
        .with_context(|| format!("failed to unstage {}", head_path.display()))?;

    // Remove the working-tree paths that HEAD does not contain (the new side
    // of a rename) before restoring the HEAD-side file.
    for path in paths {
        if head_tree
            .as_ref()
            .is_some_and(|tree| tree.get_path(path).is_ok())
        {
            continue;
        }
        delete_workdir_path(repo_path, path)?;
    }

    // Restore every path that exists in HEAD. For a rename this brings back
    // the old file; HEAD-side paths that are also in the reset set survive.
    let mut builder = CheckoutBuilder::new();
    builder.force().disable_pathspec_match(true);
    let mut has_path = false;
    for path in paths {
        if head_tree
            .as_ref()
            .is_some_and(|tree| tree.get_path(path).is_ok())
        {
            builder.path(*path);
            has_path = true;
        }
    }
    if has_path {
        repo.checkout_head(Some(&mut builder))
            .with_context(|| format!("failed to restore {}", head_path.display()))?;
    }
    Ok(())
}

fn delete_workdir_path(repo_path: &Path, rel_path: &Path) -> Result<()> {
    crate::git::validate_rel_path(rel_path)?;
    let joined = repo_path.join(rel_path);
    // Resolve with containment when the parent exists; a missing
    // parent means the path is already gone (handled as NotFound below).
    let absolute = match joined.parent() {
        Some(parent) if parent.exists() => crate::git::resolve_inside_repo(repo_path, rel_path)?,
        _ => joined,
    };
    if absolute.is_dir() && !absolute.is_symlink() {
        match std::fs::remove_dir_all(&absolute) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(anyhow::anyhow!(
                "failed to delete {}: {err}",
                rel_path.display()
            )),
        }
    } else {
        match std::fs::remove_file(&absolute) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(anyhow::anyhow!(
                "failed to delete {}: {err}",
                rel_path.display()
            )),
        }
    }
}
