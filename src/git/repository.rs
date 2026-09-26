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

/// Discard the changes of a single repository-relative path.
///
/// Semantics mirror the per-file discard of common git GUIs:
/// - Tracked file (present in `HEAD`): unstages the index entry and
///   restores the workdir content from `HEAD`, covering modified, staged
///   and deleted workdir states.
/// - New file (absent from `HEAD`, e.g. untracked or staged-new): removes
///   the index entry when present and deletes the workdir file, ignoring
///   already-missing files.
/// - Repository without any commit yet: every path counts as new, so the
///   file is unindexed and deleted from disk.
pub fn discard_file(repo_path: &Path, rel_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    // Resolve HEAD once; `None` means the repository has no commit yet.
    let head_object = repo
        .head()
        .ok()
        .and_then(|head| head.target())
        .and_then(|oid| repo.find_object(oid, None).ok());

    let in_head = match head_object.as_ref() {
        Some(object) => match object.peel_to_tree() {
            Ok(tree) => tree.get_path(rel_path).is_ok(),
            Err(_) => false,
        },
        None => false,
    };

    if !in_head {
        // New file: drop any index entry, then delete the workdir file.
        match repo.index() {
            Ok(mut index) => {
                match index.remove_path(rel_path) {
                    Ok(()) => {}
                    Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                    Err(err) => {
                        return Err(anyhow::anyhow!(
                            "failed to discard {}: {}",
                            rel_path.display(),
                            err.message()
                        ));
                    }
                }
                index.write().context("failed to write git index")?;
            }
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "failed to read git index: {}",
                    err.message()
                ));
            }
        }
        let absolute = repo_path.join(rel_path);
        if absolute.is_dir() && !absolute.is_symlink() {
            match std::fs::remove_dir_all(&absolute) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(anyhow::anyhow!(
                        "failed to delete {}: {err}",
                        rel_path.display()
                    ));
                }
            }
        } else {
            match std::fs::remove_file(&absolute) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(anyhow::anyhow!(
                        "failed to delete {}: {err}",
                        rel_path.display()
                    ));
                }
            }
        }
        return Ok(());
    }

    // Tracked file: reset the index entry to HEAD first.
    let head_object = head_object.context("failed to resolve HEAD while discarding file")?;
    let path_str = match rel_path.to_str() {
        Some(s) => s.to_string(),
        None => {
            return Err(anyhow::anyhow!(
                "cannot discard non-UTF8 path: {}",
                rel_path.display()
            ));
        }
    };
    repo.reset_default(Some(&head_object), [path_str.as_str()])
        .with_context(|| format!("failed to unstage {}", rel_path.display()))?;

    // Then restore the workdir content from HEAD for this exact path.
    let mut builder = CheckoutBuilder::new();
    builder.force().disable_pathspec_match(true).path(rel_path);
    repo.checkout_head(Some(&mut builder))
        .with_context(|| format!("failed to restore {}", rel_path.display()))?;
    Ok(())
}
