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

/// Which side of a conflict to keep when resolving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictSide {
    Ours,
    Theirs,
}

fn is_gitlink_index_entry(index: &git2::Index, rel_path: &Path) -> bool {
    index
        .get_path(rel_path, 0)
        .or_else(|| index.get_path(rel_path, 1))
        .or_else(|| index.get_path(rel_path, 2))
        .or_else(|| index.get_path(rel_path, 3))
        .is_some_and(|entry| entry.mode == 0o160000)
}

fn is_submodule_path(repo: &Repository, index: &git2::Index, rel_path: &Path) -> bool {
    if is_gitlink_index_entry(index, rel_path) {
        return true;
    }
    match repo.submodules() {
        Ok(submodules) => submodules.iter().any(|sub| sub.path() == rel_path),
        Err(_) => false,
    }
}

/// Stage a submodule by recording its current HEAD as the gitlink.
/// `index.add_path` on a submodule directory is not reliable across
/// libgit2 versions, so the entry is built explicitly.
fn stage_submodule_pointer(
    repo: &Repository,
    index: &mut git2::Index,
    rel_path: &Path,
) -> Result<()> {
    // `find_submodule` keys by .gitmodules *name*, which may differ
    // from the path; look the submodule up by path instead.
    let oid = repo
        .submodules()
        .ok()
        .and_then(|submodules| {
            submodules
                .iter()
                .find(|sub| sub.path() == rel_path)
                .and_then(|sub| sub.workdir_id().or_else(|| sub.head_id()))
        })
        .with_context(|| {
            format!(
                "submodule {} has no commit checked out; initialize it first",
                rel_path.display()
            )
        })?;
    let mut entry = index
        .get_path(rel_path, 0)
        .unwrap_or_else(|| git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: 0o160000,
            uid: 0,
            gid: 0,
            file_size: 0,
            id: git2::Oid::ZERO_SHA1,
            flags: 0,
            flags_extended: 0,
            path: Vec::new(),
        });
    entry.mode = 0o160000;
    entry.id = oid;
    entry.path = rel_path.as_os_str().as_encoded_bytes().to_vec();
    entry.flags = entry.path.len().min(0xFFF) as u16;
    index
        .add(&entry)
        .with_context(|| format!("failed to stage submodule {}", rel_path.display()))?;
    Ok(())
}

/// Resolve a conflicted path by keeping one side (`ours` = HEAD,
/// `theirs` = the incoming commit). The chosen blob is written to the
/// workdir (smudged when a filter driver applies) and staged, which
/// clears the conflict stages; choosing the deleted side removes the
/// file and its conflict entries.
pub fn resolve_conflict(repo_path: &Path, rel_path: &Path, side: ConflictSide) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let mut index = repo.index().context("failed to read git index")?;
    let conflicts = index
        .conflicts()
        .context("failed to read index conflicts")?;
    // Outer `None`: path not conflicted. Inner: chosen side's
    // (blob oid, entry mode), or `None` when that side deletes the file.
    let mut found: Option<Option<(git2::Oid, u32)>> = None;
    for conflict in conflicts {
        let conflict = conflict.context("failed to read conflict entry")?;
        let reference_path = conflict
            .ancestor
            .as_ref()
            .map(|entry| entry.path.clone())
            .or_else(|| conflict.our.as_ref().map(|entry| entry.path.clone()))
            .or_else(|| conflict.their.as_ref().map(|entry| entry.path.clone()));
        let chosen = match side {
            ConflictSide::Ours => conflict.our,
            ConflictSide::Theirs => conflict.their,
        };
        let matches =
            reference_path.is_some_and(|path| crate::git::path_from_bytes(&path) == rel_path);
        if matches {
            found = Some(chosen.map(|entry| (entry.id, entry.mode)));
            break;
        }
    }
    let chosen = found.context(format!(
        "no conflict recorded for {} in the index",
        rel_path.display()
    ))?;
    match chosen {
        Some((blob_oid, mode)) => {
            let blob = repo.find_blob(blob_oid).with_context(|| {
                format!("failed to read conflict blob for {}", rel_path.display())
            })?;
            let absolute = crate::git::resolve_inside_repo_for_save(repo_path, rel_path)?;
            std::fs::write(&absolute, blob.content())
                .with_context(|| format!("cannot write {}", rel_path.display()))?;
            if crate::git::filter::has_filter_driver(&repo, rel_path) {
                crate::git::filter::smudge_worktree_file(repo_path, rel_path)?;
            }
            let staged = git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode,
                uid: 0,
                gid: 0,
                file_size: blob.content().len() as u32,
                id: blob_oid,
                flags: rel_path.as_os_str().as_encoded_bytes().len().min(0xFFF) as u16,
                flags_extended: 0,
                path: rel_path.as_os_str().as_encoded_bytes().to_vec(),
            };
            index
                .add_frombuffer(&staged, blob.content())
                .with_context(|| {
                    format!("failed to resolve conflict for {}", rel_path.display())
                })?;
        }
        None => {
            // The chosen side deletes the file.
            let joined = repo_path.join(rel_path);
            let absolute = match joined.parent() {
                Some(parent) if parent.exists() => {
                    crate::git::resolve_inside_repo(repo_path, rel_path)?
                }
                _ => joined,
            };
            if absolute.is_file() || absolute.is_symlink() {
                let _ = std::fs::remove_file(&absolute);
            }
            for stage in 1..=3 {
                match index.remove(rel_path, stage) {
                    Ok(()) => {}
                    Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                    Err(err) => {
                        return Err(anyhow::anyhow!(
                            "failed to clear conflict stage {stage} for {}: {}",
                            rel_path.display(),
                            err.message()
                        ));
                    }
                }
            }
            let _ = index.remove_path(rel_path);
        }
    }
    index.write().context("failed to write git index")?;
    Ok(())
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
    if is_submodule_path(&repo, &index, new_path) {
        // Submodule pointer bumps stage the nested HEAD as a gitlink;
        // staging the resolved side also clears any gitlink conflict.
        stage_submodule_pointer(&repo, &mut index, new_path)?;
        index.write().context("failed to write git index")?;
        return Ok(());
    }
    let joined = repo_path.join(new_path);
    // Containment-checked resolution when the parent exists (a
    // symlinked parent escaping the repo is rejected); a missing
    // parent means the file was deleted with its directory.
    let absolute = match joined.parent() {
        Some(parent) if parent.exists() => crate::git::resolve_inside_repo(repo_path, new_path)?,
        _ => joined,
    };
    if absolute.is_symlink() {
        index
            .add_path(new_path)
            .with_context(|| format!("failed to stage {}", new_path.display()))?;
    } else if absolute.is_file() {
        // Filtered files (LFS/custom drivers) stage the *cleaned* blob;
        // plain `add_path` would store raw bytes and corrupt the repo.
        // The helper writes the index itself, so return here instead of
        // falling through to the final write with this stale snapshot.
        // Flush a pending rename-source removal first so the helper's
        // fresh index load includes it.
        if old_path != new_path {
            index.write().context("failed to write git index")?;
        }
        if crate::git::filter::stage_filtered_file(repo_path, new_path)? {
            return Ok(());
        }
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
