//! Reading working-tree status via `git2`.

use anyhow::{Context, Result};
use git2::{Repository, Status, StatusOptions};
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
        }
    }
}

/// One row of the change list. `path` is repository-relative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatus {
    pub path: PathBuf,
    pub kind: FileChangeKind,
    pub staged: bool,
    pub unstaged: bool,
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

    let mut files = Vec::with_capacity(statuses.len());
    for entry in statuses.iter() {
        let raw_path = match entry.path() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let status = entry.status();
        if status.is_empty() {
            continue;
        }
        let kind = classify(status);
        let staged = has_index_changes(status);
        let unstaged = has_worktree_changes(status);
        // Skip entries with neither side flagged (e.g. ignored leftovers).
        if !staged && !unstaged {
            continue;
        }
        files.push(FileStatus {
            path: PathBuf::from(raw_path),
            kind,
            staged,
            unstaged,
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

fn classify(status: Status) -> FileChangeKind {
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
        assert_eq!(classify(Status::WT_NEW), FileChangeKind::Untracked);
    }

    #[test]
    fn index_new_classifies_as_added() {
        assert_eq!(classify(Status::INDEX_NEW), FileChangeKind::Added);
    }

    #[test]
    fn workdir_modified_classifies_as_modified() {
        assert_eq!(classify(Status::WT_MODIFIED), FileChangeKind::Modified);
    }

    #[test]
    fn deleted_classifies_as_deleted() {
        assert_eq!(classify(Status::WT_DELETED), FileChangeKind::Deleted);
        assert_eq!(classify(Status::INDEX_DELETED), FileChangeKind::Deleted);
    }
}
