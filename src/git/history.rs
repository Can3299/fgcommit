//! Commit history: listing past commits and inspecting them.
//!
//! History reads use `Revwalk` (newest first) with an explicit limit so large
//! repositories never flood the UI. Per-commit diffs stream through the same
//! bounded [`crate::git::diff::diff_lines_from`] helper as workdir diffs.

use anyhow::{Context, Result};
use git2::{Delta, DiffFindOptions, DiffOptions, Repository, Sort};
use std::path::{Path, PathBuf};

use crate::git::diff::{FULL_DIFF_CONTEXT, MAX_DIFF_LINES, diff_lines_from};
use crate::git::{DiffLine, FileChangeKind};

/// How many commits are loaded on the first history fetch.
pub const INITIAL_HISTORY_LIMIT: usize = 50;
/// How many more commits each "Load more" request appends.
pub const HISTORY_PAGE_SIZE: usize = 50;
/// Maximum historic commit details kept in the UI cache.
pub const MAX_HISTORY_CACHE: usize = 10;

/// One row of the history list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSummary {
    /// Full commit id (hex).
    pub id: String,
    /// Short 8-char id for display.
    pub short_id: String,
    /// First line of the commit message.
    pub title: String,
    /// Remaining message lines (may be empty).
    pub body: String,
    /// Author name.
    pub author: String,
    /// Commit time as seconds since the Unix epoch.
    pub timestamp: i64,
}

/// One file changed by a historic commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoricFile {
    /// New path (the old path for deletions), commit-relative.
    pub path: PathBuf,
    /// Rename origin, present only when the commit renamed the file.
    pub old_path: Option<PathBuf>,
    pub kind: FileChangeKind,
}

/// Full details loaded when a history row is selected.
#[derive(Debug, Clone)]
pub struct CommitDetails {
    pub summary: CommitSummary,
    pub files: Vec<HistoricFile>,
}

fn summarize(commit: &git2::Commit<'_>) -> CommitSummary {
    let id = commit.id().to_string();
    let short_id: String = id.chars().take(8).collect();
    let raw_message = commit.message().unwrap_or("");
    let mut split = raw_message.splitn(2, '\n');
    let title = split.next().unwrap_or("").trim().to_string();
    let body = split.next().unwrap_or("").trim().to_string();
    let title = if title.is_empty() {
        "(empty commit message)".to_string()
    } else {
        title
    };
    let author = commit.author().name().unwrap_or("unknown").to_string();
    CommitSummary {
        id,
        short_id,
        title,
        body,
        author,
        timestamp: commit.time().seconds(),
    }
}

/// Load up to `limit` commits, newest first. Empty repositories yield an
/// empty list instead of an error.
pub fn load_history(repo_path: &Path, limit: usize) -> Result<Vec<CommitSummary>> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let head_oid = match repo.head() {
        Ok(head) => match head.target() {
            Some(oid) => oid,
            None => return Ok(Vec::new()),
        },
        Err(_) => return Ok(Vec::new()),
    };

    let mut walk = repo.revwalk().context("failed to walk commit history")?;
    walk.set_sorting(Sort::TIME)
        .context("failed to sort commit history")?;
    walk.push(head_oid)
        .context("failed to start history walk at HEAD")?;

    let mut commits = Vec::new();
    for oid in walk.take(limit) {
        let oid = oid.context("failed to read commit id during history walk")?;
        let commit = repo
            .find_commit(oid)
            .with_context(|| format!("failed to resolve commit {oid}"))?;
        commits.push(summarize(&commit));
    }
    Ok(commits)
}

/// Resolve the "old" tree a commit is diffed against: its first parent, or
/// an empty tree for root commits.
fn old_tree_for<'repo>(
    repo: &'repo Repository,
    commit: &git2::Commit<'repo>,
) -> Result<git2::Tree<'repo>> {
    if commit.parent_count() > 0 {
        let parent = commit
            .parent(0)
            .context("failed to resolve first parent commit")?;
        parent.tree().context("failed to resolve parent tree")
    } else {
        let tree_id = repo
            .treebuilder(None)
            .context("failed to build empty tree")?
            .write()
            .context("failed to write empty tree")?;
        repo.find_tree(tree_id)
            .context("failed to resolve empty tree")
    }
}

fn delta_to_kind(status: Delta) -> FileChangeKind {
    match status {
        Delta::Added | Delta::Copied => FileChangeKind::Added,
        Delta::Deleted => FileChangeKind::Deleted,
        Delta::Renamed => FileChangeKind::Renamed,
        Delta::Typechange => FileChangeKind::TypeChanged,
        Delta::Modified
        | Delta::Unmodified
        | Delta::Ignored
        | Delta::Untracked
        | Delta::Unreadable
        | Delta::Conflicted => FileChangeKind::Modified,
    }
}

/// Load a commit's summary plus the list of files it changed.
///
/// Merge commits are diffed against their first parent, so the file list is
/// always shown.
pub fn load_commit_details(repo_path: &Path, oid_hex: &str) -> Result<CommitDetails> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = git2::Oid::from_str(oid_hex)
        .map_err(|err| anyhow::anyhow!("invalid commit id {oid_hex}: {err}"))?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve commit {oid_hex}"))?;
    let summary = summarize(&commit);

    let old_tree = old_tree_for(&repo, &commit)?;
    let new_tree = commit.tree().context("failed to resolve commit tree")?;

    let mut opts = DiffOptions::new();
    opts.context_lines(0).minimal(true).include_untracked(false);

    let mut diff = repo
        .diff_tree_to_tree(Some(&old_tree), Some(&new_tree), Some(&mut opts))
        .context("failed to compute commit diff")?;
    let mut find_opts = DiffFindOptions::new();
    find_opts.renames(true);
    diff.find_similar(Some(&mut find_opts))
        .context("failed to detect renames in commit diff")?;

    let files_cell = std::cell::RefCell::new(Vec::<HistoricFile>::new());
    diff.foreach(
        &mut |delta, _progress| {
            let status = delta.status();
            // Raw pathname bytes keep non-UTF-8 names intact.
            let raw = if status == Delta::Deleted {
                delta.old_file().path_bytes()
            } else {
                delta.new_file().path_bytes()
            };
            if let Some(bytes) = raw {
                let path = crate::git::path_from_bytes(bytes);
                let old_path = if status == Delta::Renamed {
                    delta
                        .old_file()
                        .path_bytes()
                        .map(crate::git::path_from_bytes)
                } else {
                    None
                };
                let kind = if delta.new_file().mode() == git2::FileMode::Commit
                    || delta.old_file().mode() == git2::FileMode::Commit
                {
                    FileChangeKind::Submodule
                } else {
                    delta_to_kind(status)
                };
                files_cell.borrow_mut().push(HistoricFile {
                    path,
                    old_path,
                    kind,
                });
            }
            true
        },
        None,
        None,
        None,
    )
    .map_err(|err| anyhow::anyhow!("failed to stream commit files: {}", err.message()))?;

    let mut files = files_cell.into_inner();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    // Bound the file list so giant commits cannot freeze the UI.
    files.truncate(MAX_DIFF_LINES);

    Ok(CommitDetails { summary, files })
}

/// Load the per-file diff of one file inside a historic commit.
///
/// `old_path` is the rename origin when the commit renamed the file. Loading
/// both endpoints lets libgit2 keep the rename delta instead of reporting a
/// deletion plus an addition.
///
/// Loads with full context so the UI can collapse long unchanged runs into
/// per-hunk expandable gaps. Both sides come from commit trees (never the
/// workdir), so the result is stable regardless of later working-copy edits.
pub fn load_commit_file_diff(
    repo_path: &Path,
    oid_hex: &str,
    old_path: Option<&Path>,
    rel_path: &Path,
) -> Result<Vec<DiffLine>> {
    load_commit_file_diff_with_context(repo_path, oid_hex, old_path, rel_path, FULL_DIFF_CONTEXT)
}

/// Same as [`load_commit_file_diff`] with an explicit context size.
pub fn load_commit_file_diff_with_context(
    repo_path: &Path,
    oid_hex: &str,
    old_path: Option<&Path>,
    rel_path: &Path,
    context_lines: u32,
) -> Result<Vec<DiffLine>> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = git2::Oid::from_str(oid_hex)
        .map_err(|err| anyhow::anyhow!("invalid commit id {oid_hex}: {err}"))?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve commit {oid_hex}"))?;

    let old_tree = old_tree_for(&repo, &commit)?;
    let new_tree = commit.tree().context("failed to resolve commit tree")?;

    let is_rename = old_path.is_some_and(|old| old != rel_path);

    let mut opts = DiffOptions::new();
    opts.context_lines(context_lines)
        .interhunk_lines(context_lines)
        .minimal(true)
        // Literal pathspec match: historic file names are paths, not patterns.
        .disable_pathspec_match(true)
        .pathspec(rel_path)
        .include_untracked(false);
    if let Some(old_path) = old_path
        && old_path != rel_path
    {
        opts.pathspec(old_path);
    }

    let mut diff = repo
        .diff_tree_to_tree(Some(&old_tree), Some(&new_tree), Some(&mut opts))
        .context("failed to compute commit file diff")?;

    if is_rename {
        let mut find_opts = DiffFindOptions::new();
        find_opts.renames(true);
        diff.find_similar(Some(&mut find_opts))
            .context("failed to detect renames in commit file diff")?;
    }

    let (lines, _matched) = diff_lines_from(&diff)?;
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::{load_commit_details, load_commit_file_diff, load_history};
    use std::path::Path;

    #[test]
    fn empty_repo_yields_empty_history() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        git2::Repository::init(dir.path()).expect("test repo must init");
        let history = load_history(dir.path(), 50).expect("history must load");
        assert!(history.is_empty());
    }

    #[test]
    fn history_lists_commits_newest_first() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path();
        git2::Repository::init(repo_path).expect("test repo must init");

        std::fs::write(repo_path.join("a.txt"), "one\n").expect("write must work");
        crate::git::stage::stage_file(repo_path, Path::new("a.txt")).expect("stage must work");
        crate::git::create_commit(repo_path, "first commit", "first body")
            .expect("commit must work");

        std::fs::write(repo_path.join("b.txt"), "two\n").expect("write must work");
        crate::git::stage::stage_file(repo_path, Path::new("b.txt")).expect("stage must work");
        crate::git::create_commit(repo_path, "second commit", "").expect("commit must work");

        let history = load_history(repo_path, 50).expect("history must load");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].title, "second commit");
        assert_eq!(history[1].title, "first commit");
        assert_eq!(history[1].body, "first body");
        assert_eq!(history[0].short_id.len(), 8);

        let details = load_commit_details(repo_path, &history[1].id).expect("details must load");
        assert_eq!(details.files.len(), 1);
        assert_eq!(details.files[0].path, std::path::PathBuf::from("a.txt"));

        let diff = load_commit_file_diff(repo_path, &history[0].id, None, Path::new("b.txt"))
            .expect("file diff must load");
        assert!(
            diff.iter()
                .any(|l| matches!(l.kind, crate::git::DiffLineKind::Added))
        );
    }

    #[test]
    fn merge_commit_shows_changed_files() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path();
        let repo = git2::Repository::init(repo_path).expect("test repo must init");

        std::fs::write(repo_path.join("base.txt"), "base\n").expect("write must work");
        crate::git::stage::stage_file(repo_path, Path::new("base.txt")).expect("stage must work");
        crate::git::create_commit(repo_path, "base", "").expect("commit must work");

        // Feature branch with its own file.
        let head = repo.head().expect("HEAD must exist");
        let head_commit = repo
            .find_commit(head.target().expect("HEAD must have target"))
            .expect("head commit must resolve");
        repo.branch("feature", &head_commit, false)
            .expect("branch must be created");
        repo.set_head("refs/heads/feature")
            .expect("checkout feature must work");
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        repo.checkout_head(Some(&mut checkout))
            .expect("checkout must work");
        std::fs::write(repo_path.join("feature.txt"), "feat\n").expect("write must work");
        crate::git::stage::stage_file(repo_path, Path::new("feature.txt"))
            .expect("stage must work");
        crate::git::create_commit(repo_path, "feature work", "").expect("commit must work");
        let feature_oid = repo
            .head()
            .expect("HEAD must exist")
            .target()
            .expect("HEAD must have target");

        // Back on master with a different file.
        repo.set_head("refs/heads/master")
            .expect("checkout master must work");
        repo.checkout_head(Some(&mut checkout))
            .expect("checkout must work");
        std::fs::write(repo_path.join("master.txt"), "m\n").expect("write must work");
        crate::git::stage::stage_file(repo_path, Path::new("master.txt")).expect("stage must work");
        crate::git::create_commit(repo_path, "master work", "").expect("commit must work");
        let master_oid = repo
            .head()
            .expect("HEAD must exist")
            .target()
            .expect("HEAD must have target");

        // Merge feature into master (disjoint files, no conflicts).
        let master_commit = repo.find_commit(master_oid).expect("master must resolve");
        let feature_commit = repo.find_commit(feature_oid).expect("feature must resolve");
        let annotated = repo
            .find_annotated_commit(feature_oid)
            .expect("annotated commit must resolve");
        repo.merge(&[&annotated], None, None)
            .expect("merge must work");
        assert!(!repo.index().expect("index must load").has_conflicts());
        let mut index = repo.index().expect("index must load");
        let tree_id = index.write_tree().expect("tree must write");
        let tree = repo.find_tree(tree_id).expect("tree must resolve");
        let sig = git2::Signature::now("Test", "test@localhost").expect("sig must build");
        let merge_oid = repo
            .commit(
                Some("HEAD"),
                &sig,
                &sig,
                "merge feature",
                &tree,
                &[&master_commit, &feature_commit],
            )
            .expect("merge commit must be created");
        drop(master_commit);
        drop(feature_commit);
        drop(tree);
        drop(index);

        let merge_hex = merge_oid.to_string();
        let details = load_commit_details(repo_path, &merge_hex).expect("merge details must load");
        assert!(
            !details.files.is_empty(),
            "merge commit must list changed files"
        );
    }

    #[test]
    fn rename_file_diff_keeps_modification_against_old_path() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path();
        git2::Repository::init(repo_path).expect("test repo must init");

        std::fs::write(repo_path.join("old.txt"), "one\ntwo\n").expect("write must work");
        crate::git::stage::stage_file(repo_path, Path::new("old.txt")).expect("stage must work");
        crate::git::create_commit(repo_path, "add", "").expect("commit must work");

        std::fs::rename(repo_path.join("old.txt"), repo_path.join("new.txt"))
            .expect("rename must work");
        std::fs::write(repo_path.join("new.txt"), "one\ntwo\nthree\n").expect("write must work");
        let file = crate::git::load_status(repo_path)
            .expect("status must load")
            .into_iter()
            .next()
            .expect("rename must be listed");
        crate::git::stage_status(repo_path, &file).expect("stage rename must work");
        crate::git::create_commit(repo_path, "rename and edit", "").expect("commit must work");

        let history = load_history(repo_path, 10).expect("history must load");
        let details = load_commit_details(repo_path, &history[0].id).expect("details must load");
        assert_eq!(details.files.len(), 1);
        let renamed = &details.files[0];
        assert_eq!(renamed.path, std::path::PathBuf::from("new.txt"));
        assert_eq!(renamed.old_path, Some(std::path::PathBuf::from("old.txt")));

        let diff = load_commit_file_diff(
            repo_path,
            &history[0].id,
            renamed.old_path.as_deref(),
            &renamed.path,
        )
        .expect("renamed file diff must load");
        assert!(
            diff.iter().any(|line| {
                matches!(line.kind, crate::git::DiffLineKind::Added) && line.content == "three"
            }),
            "the appended line must be shown as added"
        );
        assert!(
            !diff
                .iter()
                .any(|line| matches!(line.kind, crate::git::DiffLineKind::Removed)),
            "shared rename content must not be shown as removed"
        );
    }
}
