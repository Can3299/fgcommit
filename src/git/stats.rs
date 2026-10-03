//! Aggregate change statistics for the Changes panel hover summary.
//!
//! Line counts come from a zero-context workdir diff streamed through
//! `Diff::foreach`, so only changed lines are visited and no per-line Vec is
//! built. Untracked files are excluded from that diff and counted separately
//! with a per-file cap, so huge repositories stay responsive.

use anyhow::{Context, Result};
use git2::{DiffOptions, Repository};
use std::cell::Cell;
use std::io::BufRead;
use std::path::Path;

use crate::git::status::{FileChangeKind, load_status};

/// Changed lines visited before counting stops early.
const MAX_STATS_LINES: usize = 500_000;
/// Lines counted per untracked file before stopping early.
const MAX_UNTRACKED_LINES_PER_FILE: usize = 50_000;
/// Untracked files larger than this are skipped (counts stay capped).
const MAX_UNTRACKED_BYTES: u64 = 10 * 1024 * 1024;

/// Aggregate statistics over the current working-copy changes.
///
/// `Clone + Debug` so it can travel inside `Message` across background tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesStats {
    /// Number of changed paths (same set as the Changes list).
    pub files_changed: usize,
    /// Total added lines across tracked diffs and untracked files.
    pub added_lines: usize,
    /// Total removed lines across tracked diffs.
    pub removed_lines: usize,
    /// Number of files with staged changes.
    pub staged_files: usize,
    /// Number of files with unstaged changes.
    pub unstaged_files: usize,
    /// True when a cap was hit, so counts are a lower bound.
    pub truncated: bool,
}

/// Compute aggregate statistics for the working copy at `repo_path`.
///
/// Combines `load_status` (file counts) with a zero-context
/// `diff_tree_to_workdir_with_index` streamed through `Diff::foreach` (line
/// counts). Untracked files are counted as added lines with a per-file cap.
pub fn compute_changes_stats(repo_path: &Path) -> Result<ChangesStats> {
    let files = load_status(repo_path)?;
    let files_changed = files.len();
    let staged_files = files.iter().filter(|f| f.staged).count();
    let unstaged_files = files.iter().filter(|f| f.unstaged).count();

    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let mut opts = DiffOptions::new();
    opts.context_lines(0)
        .interhunk_lines(0)
        .minimal(true)
        .include_untracked(false);

    let head_tree = repo
        .head()
        .ok()
        .and_then(|h| h.target())
        .and_then(|oid| repo.find_commit(oid).ok())
        .and_then(|c| c.tree().ok());

    let diff = repo
        .diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut opts))
        .context("failed to compute diff")?;

    let added = Cell::new(0usize);
    let removed = Cell::new(0usize);
    let foreach_result = diff.foreach(
        &mut |_file, _progress| true,
        None,
        None,
        Some(&mut |_file, _hunk, line| {
            if added.get().saturating_add(removed.get()) >= MAX_STATS_LINES {
                return false;
            }
            match line.origin() {
                '+' => added.set(added.get().saturating_add(1)),
                '-' => removed.set(removed.get().saturating_add(1)),
                _ => {}
            }
            true
        }),
    );

    let mut truncated = false;
    if let Err(err) = foreach_result {
        // Returning `false` from a `foreach` callback aborts iteration with
        // `GIT_EUSER`. The only abort path above is hitting `MAX_STATS_LINES`,
        // so treat that code as expected truncation instead of a failure.
        let is_truncation_abort = err.code() == git2::ErrorCode::User
            && added.get().saturating_add(removed.get()) >= MAX_STATS_LINES;
        if !is_truncation_abort {
            return Err(anyhow::anyhow!("failed to stream diff: {}", err.message()));
        }
        truncated = true;
    }

    let mut added_lines = added.get();
    let removed_lines = removed.get();

    // Untracked files are excluded from the diff above; count their lines as
    // added. Files that vanish mid-count are skipped silently (best effort).
    for file in &files {
        if file.kind != FileChangeKind::Untracked {
            continue;
        }
        if let Ok((lines, hit_cap)) = count_untracked_lines(repo_path, &file.path) {
            added_lines = added_lines.saturating_add(lines);
            truncated = truncated || hit_cap;
        }
    }

    Ok(ChangesStats {
        files_changed,
        added_lines,
        removed_lines,
        staged_files,
        unstaged_files,
        truncated,
    })
}

/// Count lines of an untracked file as added lines.
///
/// Returns the line count plus whether a cap was hit. Binary content (a NUL
/// byte in the scanned prefix) contributes no lines. Missing or unreadable
/// files are reported as an error so the caller can skip them silently.
fn count_untracked_lines(repo_path: &Path, rel_path: &Path) -> Result<(usize, bool)> {
    let absolute = repo_path.join(rel_path);
    let metadata = std::fs::metadata(&absolute)
        .with_context(|| format!("cannot read {}", rel_path.display()))?;
    if !metadata.is_file() {
        return Ok((0, false));
    }
    if metadata.len() > MAX_UNTRACKED_BYTES {
        return Ok((0, true));
    }
    let file = std::fs::File::open(&absolute)
        .with_context(|| format!("cannot read {}", rel_path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let mut buf = Vec::new();
    let mut count = 0usize;
    loop {
        buf.clear();
        let read = reader
            .read_until(b'\n', &mut buf)
            .with_context(|| format!("cannot read {}", rel_path.display()))?;
        if read == 0 {
            break;
        }
        if buf.contains(&0) {
            return Ok((0, false));
        }
        count = count.saturating_add(1);
        if count >= MAX_UNTRACKED_LINES_PER_FILE {
            return Ok((count, true));
        }
    }
    Ok((count, false))
}

#[cfg(test)]
mod tests {
    use super::{compute_changes_stats, count_untracked_lines};
    use std::path::{Path, PathBuf};

    fn init_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path().to_path_buf();
        git2::Repository::init(&repo_path).expect("test repo must init");
        (dir, repo_path)
    }

    fn write_file(repo: &Path, name: &str, content: &str) {
        std::fs::write(repo.join(name), content).expect("test file must be writable");
    }

    #[test]
    fn empty_repo_yields_zero_stats() {
        let (_tmp, repo) = init_repo();
        let stats = compute_changes_stats(&repo).expect("stats must compute");
        assert_eq!(stats.files_changed, 0);
        assert_eq!(stats.added_lines, 0);
        assert_eq!(stats.removed_lines, 0);
        assert_eq!(stats.staged_files, 0);
        assert_eq!(stats.unstaged_files, 0);
        assert!(!stats.truncated);
    }

    #[test]
    fn modified_file_counts_added_and_removed_lines() {
        let (_tmp, repo) = init_repo();
        write_file(&repo, "notes.txt", "one\ntwo\nthree\n");
        crate::git::stage_file(&repo, Path::new("notes.txt")).expect("stage must work");
        crate::git::create_commit(&repo, "add notes", "").expect("commit must work");

        write_file(&repo, "notes.txt", "one\nTWO\nthree\nfour\n");
        let stats = compute_changes_stats(&repo).expect("stats must compute");
        assert_eq!(stats.files_changed, 1);
        assert_eq!(stats.added_lines, 2, "one changed + one appended");
        assert_eq!(stats.removed_lines, 1, "one changed");
        assert_eq!(stats.staged_files, 0);
        assert_eq!(stats.unstaged_files, 1);
        assert!(!stats.truncated);
    }

    #[test]
    fn untracked_file_counts_as_added_lines() {
        let (_tmp, repo) = init_repo();
        write_file(&repo, "new.txt", "a\nb\nc\nd\n");
        let stats = compute_changes_stats(&repo).expect("stats must compute");
        assert_eq!(stats.files_changed, 1);
        assert_eq!(stats.added_lines, 4);
        assert_eq!(stats.removed_lines, 0);
        assert_eq!(stats.unstaged_files, 1);
    }

    #[test]
    fn staged_new_file_reports_staged_count() {
        let (_tmp, repo) = init_repo();
        write_file(&repo, "staged.txt", "x\ny\n");
        crate::git::stage_file(&repo, Path::new("staged.txt")).expect("stage must work");
        let stats = compute_changes_stats(&repo).expect("stats must compute");
        assert_eq!(stats.files_changed, 1);
        assert_eq!(stats.staged_files, 1);
        // A staged new file on an empty HEAD is part of the index diff.
        assert_eq!(stats.added_lines, 2);
    }

    #[test]
    fn untracked_counter_skips_binary_content() {
        let (_tmp, repo) = init_repo();
        std::fs::write(repo.join("blob.bin"), [0u8, 1, 2, 3, b'\n']).expect("write must work");
        let (lines, capped) =
            count_untracked_lines(&repo, Path::new("blob.bin")).expect("count must work");
        assert_eq!(lines, 0);
        assert!(!capped);
    }
}
