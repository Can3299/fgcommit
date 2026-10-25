//! Git operations backed exclusively by `git2` (libgit2 bindings).
//!
//! No system `git` binary is ever invoked. Every public function returns
//! `anyhow::Result` so callers can surface errors in the UI.

pub mod commit;
pub mod diff;
pub mod history;
pub mod history_ops;
pub mod repository;
pub mod stage;
pub mod stash;
pub mod stats;
pub mod status;

#[cfg(test)]
mod workflow_tests;

pub use commit::create_commit;
pub use diff::{
    DiffLine, DiffLineKind, build_inline_model, diff_covers_base, is_binary_diff,
    is_truncated_diff, load_diff, load_text_content, render_inline_save, save_file_content,
    split_content_lines, strip_trailing_cr,
};
pub use history::{
    CommitDetails, CommitSummary, HistoricFile, MAX_HISTORY_CACHE, load_commit_details,
    load_commit_file_diff, load_history,
};
pub use history_ops::{
    checkout_commit, create_branch_at_commit, reset_hard_to_commit, revert_commit,
};
pub use repository::{default_repo_path, discard_all_changes, discard_status, discover_repo};
pub use stage::{stage_status, unstage_status};
pub use stash::{StashEntry, drop_stash, list_stashes, pop_stash, stash_push};
pub use stats::{ChangesStats, compute_changes_stats};
pub use status::{FileChangeKind, FileStatus, load_status};

use thiserror::Error;

/// Typed errors for the git layer. They are converted into `anyhow::Error`
/// at the call site so the UI only deals with message strings.
#[derive(Debug, Error)]
pub enum GitError {
    #[error("nothing staged to commit")]
    NothingStaged,
    #[error("commit title is empty")]
    EmptyTitle,
    #[error("git operation failed: {0}")]
    Git(String),
}

impl From<git2::Error> for GitError {
    fn from(err: git2::Error) -> Self {
        GitError::Git(err.message().to_string())
    }
}
