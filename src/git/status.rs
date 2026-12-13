//! Reading working-tree status via `git2`.

use anyhow::{Context, Result};
use git2::{DiffDelta, FileMode, Repository, Status, StatusEntry, StatusOptions};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The kind of change detected for a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    TypeChanged,
    Untracked,
    /// Unmerged (conflicted) entry: the index holds conflict stages.
    Conflicted,
    /// Gitlink entry pointing at a submodule commit.
    Submodule,
}

impl FileChangeKind {
    /// Single-letter VS Code style code.
    pub fn code(self) -> &'static str {
        match self {
            FileChangeKind::Modified => "M",
            FileChangeKind::Added => "A",
            FileChangeKind::Deleted => "D",
            FileChangeKind::Renamed => "R",
            FileChangeKind::TypeChanged => "T",
            FileChangeKind::Untracked => "U",
            FileChangeKind::Conflicted => "!",
            FileChangeKind::Submodule => "S",
        }
    }

    /// Human readable label (used in tooltips and logs).
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            FileChangeKind::Modified => "Modified",
            FileChangeKind::Added => "Added",
            FileChangeKind::Deleted => "Deleted",
            FileChangeKind::Renamed => "Renamed",
            FileChangeKind::TypeChanged => "Type changed",
            FileChangeKind::Untracked => "Untracked",
            FileChangeKind::Conflicted => "Conflicted",
            FileChangeKind::Submodule => "Submodule",
        }
    }
}

/// Old and new repository-relative paths of one side of a change.
///
/// A rename is represented by distinct paths; additions, deletions and
/// modifications carry the same path on both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathChange {
    pub old_path: PathBuf,
    pub new_path: PathBuf,
}

/// One row of the change list. `path` is repository-relative.
///
/// `path` always points at the newest side of the change (the working-tree
/// path when an unstaged change exists, otherwise the index path), so the
/// change list and diff tabs can address the file that exists on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatus {
    pub path: PathBuf,
    pub kind: FileChangeKind,
    pub staged: bool,
    pub unstaged: bool,
    /// HEAD -> index change, present when the entry has staged changes.
    pub index_change: Option<PathChange>,
    /// index -> working-tree change, present when the entry has unstaged
    /// changes.
    pub workdir_change: Option<PathChange>,
    /// True when the index holds unmerged conflict stages for this path.
    pub conflicted: bool,
    /// Submodule commit recorded in HEAD/the index, when this entry is a
    /// gitlink known to `Repository::submodules`.
    pub submodule_recorded: Option<String>,
    /// Submodule commit currently checked out in the worktree, when the
    /// submodule repository can be opened.
    pub submodule_current: Option<String>,
}

impl FileStatus {
    /// Old path of a rename, or `None` when the paths did not change.
    ///
    /// The HEAD-side path is preferred so a staged rename followed by a
    /// working-tree rename (`A -> B -> C`) still reports `A` as the origin.
    pub fn old_path(&self) -> Option<&Path> {
        let old_path = self
            .index_change
            .as_ref()
            .map(|change| change.old_path.as_path())
            .or_else(|| {
                self.workdir_change
                    .as_ref()
                    .map(|change| change.old_path.as_path())
            })?;
        (old_path != self.path.as_path()).then_some(old_path)
    }

    /// Paths to reset for an unstage operation.
    ///
    /// Unstaging a rename must restore the old index entry and drop the new
    /// one, so both endpoints are needed.
    pub fn unstage_paths(&self) -> (&Path, &Path) {
        match self.index_change.as_ref() {
            Some(change) => (change.old_path.as_path(), change.new_path.as_path()),
            None => (self.path.as_path(), self.path.as_path()),
        }
    }

    /// Whether this entry addresses a submodule gitlink.
    pub fn is_submodule(&self) -> bool {
        self.kind == FileChangeKind::Submodule
            || self.submodule_recorded.is_some()
            || self.submodule_current.is_some()
    }

    /// Paths to stage for a working-tree change.
    ///
    /// The old index entry is removed and the new working-tree path is added,
    /// which records a rename as a deletion plus an addition in the index.
    pub fn stage_paths(&self) -> (&Path, &Path) {
        match self.workdir_change.as_ref() {
            Some(change) => (change.old_path.as_path(), change.new_path.as_path()),
            None => (self.path.as_path(), self.path.as_path()),
        }
    }
}

fn path_change(delta: &DiffDelta<'_>) -> Option<PathChange> {
    Some(PathChange {
        old_path: crate::git::path_from_bytes(delta.old_file().path_bytes()?),
        new_path: crate::git::path_from_bytes(delta.new_file().path_bytes()?),
    })
}

/// Whether either side of the entry is a gitlink (submodule) delta.
fn entry_is_gitlink(entry: &StatusEntry<'_>) -> bool {
    let is_commit = |delta: Option<DiffDelta<'_>>| {
        delta.is_some_and(|d| {
            d.new_file().mode() == FileMode::Commit || d.old_file().mode() == FileMode::Commit
        })
    };
    is_commit(entry.head_to_index()) || is_commit(entry.index_to_workdir())
}

/// Submodule oids keyed by repository-relative path: recorded commit
/// (`head_id`) and worktree commit (`workdir_id`) per `git2::Submodule`.
fn submodule_oids(repo: &Repository) -> HashMap<PathBuf, (Option<String>, Option<String>)> {
    let mut map = HashMap::new();
    if let Ok(submodules) = repo.submodules() {
        for sub in &submodules {
            let recorded = sub.head_id().map(|oid| oid.to_string());
            let current = sub.workdir_id().map(|oid| oid.to_string());
            map.insert(sub.path().to_path_buf(), (recorded, current));
        }
    }
    map
}

/// Load the status of `repo_path`.
///
/// Returns one entry per changed path. A path may carry both staged and
/// unstaged changes at once; the UI renders Stage/Unstage buttons from the
/// two flags.
pub fn load_status(repo_path: &Path) -> Result<Vec<FileStatus>> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        .renames_head_to_index(true)
        .renames_index_to_workdir(true)
        .sort_case_sensitively(true);

    let statuses = repo
        .statuses(Some(&mut opts))
        .context("failed to read git status")?;

    let submodules = submodule_oids(&repo);

    let mut files = Vec::with_capacity(statuses.len());
    for entry in statuses.iter() {
        let status = entry.status();
        if status.is_empty() {
            continue;
        }
        let staged = has_index_changes(status);
        let unstaged = has_worktree_changes(status);
        let conflicted = status.intersects(Status::CONFLICTED);
        // Skip entries with neither side flagged (e.g. ignored leftovers).
        // Conflicted entries are always shown: resolving them is the
        // primary action on a merge.
        if !staged && !unstaged && !conflicted {
            continue;
        }
        let index_change = if staged {
            entry.head_to_index().as_ref().and_then(path_change)
        } else {
            None
        };
        let workdir_change = if unstaged {
            entry.index_to_workdir().as_ref().and_then(path_change)
        } else {
            None
        };
        // `StatusEntry::path()` returns the old path for renames, so build the
        // display path from the newest delta instead. Falling back to the raw
        // entry keeps unusual entries (e.g. missing delta paths) visible.
        // The fallback uses raw bytes: `entry.path()` is `&str`-based and
        // would silently drop non-UTF-8 names.
        let path = workdir_change
            .as_ref()
            .map(|change| change.new_path.clone())
            .or_else(|| index_change.as_ref().map(|change| change.new_path.clone()))
            .or_else(|| {
                let bytes = entry.path_bytes();
                (!bytes.is_empty()).then(|| crate::git::path_from_bytes(bytes))
            });
        let Some(path) = path else {
            continue;
        };
        let (sub_rec, sub_cur) = submodules.get(&path).cloned().unwrap_or((None, None));
        let is_submodule = entry_is_gitlink(&entry) || submodules.contains_key(&path);
        files.push(FileStatus {
            kind: classify(status, conflicted, is_submodule),
            path,
            staged,
            unstaged,
            index_change,
            workdir_change,
            conflicted,
            submodule_recorded: sub_rec,
            submodule_current: sub_cur,
        });
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn has_index_changes(status: Status) -> bool {
    status.intersects(
        Status::INDEX_NEW
            | Status::INDEX_MODIFIED
            | Status::INDEX_DELETED
            | Status::INDEX_RENAMED
            | Status::INDEX_TYPECHANGE,
    )
}

fn has_worktree_changes(status: Status) -> bool {
    status.intersects(
        Status::WT_NEW
            | Status::WT_MODIFIED
            | Status::WT_DELETED
            | Status::WT_RENAMED
            | Status::WT_TYPECHANGE,
    )
}

fn classify(status: Status, conflicted: bool, is_submodule: bool) -> FileChangeKind {
    if conflicted {
        return FileChangeKind::Conflicted;
    }
    if is_submodule {
        return FileChangeKind::Submodule;
    }
    if status.intersects(Status::WT_NEW | Status::INDEX_NEW) {
        // `git2` reports untracked workdir files as WT_NEW without any
        // index flag; added-to-index files carry INDEX_NEW.
        if status.intersects(Status::INDEX_NEW) {
            FileChangeKind::Added
        } else {
            FileChangeKind::Untracked
        }
    } else if status.intersects(Status::INDEX_RENAMED | Status::WT_RENAMED) {
        FileChangeKind::Renamed
    } else if status.intersects(Status::INDEX_DELETED | Status::WT_DELETED) {
        FileChangeKind::Deleted
    } else if status.intersects(Status::INDEX_TYPECHANGE | Status::WT_TYPECHANGE) {
        FileChangeKind::TypeChanged
    } else {
        FileChangeKind::Modified
    }
}

#[cfg(test)]
mod tests {
    use super::{FileChangeKind, classify};
    use git2::Status;

    #[test]
    fn untracked_classifies_as_untracked() {
        assert_eq!(
            classify(Status::WT_NEW, false, false),
            FileChangeKind::Untracked
        );
    }

    #[test]
    fn index_new_classifies_as_added() {
        assert_eq!(
            classify(Status::INDEX_NEW, false, false),
            FileChangeKind::Added
        );
    }

    #[test]
    fn workdir_modified_classifies_as_modified() {
        assert_eq!(
            classify(Status::WT_MODIFIED, false, false),
            FileChangeKind::Modified
        );
    }

    #[test]
    fn deleted_classifies_as_deleted() {
        assert_eq!(
            classify(Status::WT_DELETED, false, false),
            FileChangeKind::Deleted
        );
        assert_eq!(
            classify(Status::INDEX_DELETED, false, false),
            FileChangeKind::Deleted
        );
    }

    #[test]
    fn conflicted_and_submodule_take_precedence() {
        assert_eq!(
            classify(Status::WT_MODIFIED, true, false),
            FileChangeKind::Conflicted
        );
        assert_eq!(
            classify(Status::WT_MODIFIED, false, true),
            FileChangeKind::Submodule
        );
        // A conflicted submodule path resolves as a conflict first.
        assert_eq!(
            classify(Status::WT_MODIFIED, true, true),
            FileChangeKind::Conflicted
        );
    }
}
