//! Git operations backed exclusively by `git2` (libgit2 bindings).
//!
//! No system `git` binary is ever invoked. Every public function returns
//! `anyhow::Result` so callers can surface errors in the UI.

pub mod commit;
pub mod diff;
pub mod filter;
pub mod history;
pub mod history_ops;
pub mod hooks;
pub mod message;
pub mod partial;
pub mod remote;
pub mod repository;
pub mod stage;
pub mod stash;
pub mod stats;
pub mod status;

#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod workflow_tests;

/// Initialize a test repository with a local commit identity so tests do not
/// depend on the user's global Git configuration.
#[cfg(test)]
pub(crate) fn init_test_repo(path: &std::path::Path) -> git2::Repository {
    let repo = git2::Repository::init(path).expect("test repo must init");
    let mut config = repo.config().expect("config must load");
    config
        .set_str("user.name", "Test User")
        .expect("name must set");
    config
        .set_str("user.email", "test@example.com")
        .expect("email must set");
    repo
}

pub use commit::{CommitOptions, create_commit, create_commit_with_options};
pub use diff::{
    DiffLine, DiffLineKind, DiffMode, build_inline_model, diff_covers_base, is_binary_diff,
    is_truncated_diff, load_diff, load_diff_with_mode, load_text_content, render_inline_save,
    save_file_content, split_content_lines, strip_trailing_cr,
};
pub use filter::filter_driver_for_path;
pub use history::{
    CommitDetails, CommitSummary, HistoricFile, MAX_HISTORY_CACHE, load_commit_details,
    load_commit_file_diff, load_history,
};
pub use history_ops::{
    SoftUndoInfo, checkout_commit, create_branch_at_commit, head_message, reset_hard_to_commit,
    revert_commit, soft_undo_last_commit,
};
pub use hooks::run_hook;
pub use message::{
    CleanupMode, append_signoff, cleanup_message, load_commit_template, split_message,
    split_title_body,
};
pub use partial::{LineSelection, stage_lines, stage_selected_lines};
pub use remote::{
    BranchUpstream, CredentialKind, ForcePushPlan, GitIdentity, IdentityProfile, PullOutcome,
    PullOutcomeKind, PushOutcome, RemoteCredentialPreference, RemoteInfo, RemoteSnapshot,
    SessionCredential, SyncCommit, SyncGraph, SyncStateKind, add_remote, auth_kind_label,
    branch_upstream, credential_attempt_order, default_remote_name, effective_remote_name,
    effective_remote_name_with_upstream, fetch_remote, has_credential_helper, is_auth_required,
    is_https_url, is_ssh_url, list_remotes, load_identity, parse_remote_host_user,
    prepare_force_push, pull_remote, push_remote, redact_text, redact_url, remote_snapshot,
    remove_remote, rename_remote, set_identity, short_id, sync_graph, update_remote,
    validate_identity, verify_force_push_guard,
};
pub use repository::{
    HeadKind, RepoInfo, RepoStateKind, abort_merge, create_branch_at_head, default_repo_path,
    discard_all_changes, discard_status, discover_repo, load_repo_info,
};
pub use stage::{ConflictSide, resolve_conflict, stage_status, unstage_status};
pub use stash::{StashEntry, drop_stash, list_stashes, pop_stash, stash_push};
pub use stats::{ChangesStats, compute_changes_stats};
pub use status::{FileChangeKind, FileStatus, load_status};

use anyhow::{Context, Result};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

/// Typed errors for the git layer. They are converted into `anyhow::Error`
/// at the call site so the UI only deals with message strings.
#[derive(Debug, Error)]
pub enum GitError {
    #[error("nothing staged to commit")]
    NothingStaged,
    #[error("commit title is empty")]
    EmptyTitle,
    #[error(
        "no git identity configured: set your name and email address in the Remote sidebar, then try committing again"
    )]
    MissingIdentity,
    #[error("git operation failed: {0}")]
    Git(String),
}

impl From<git2::Error> for GitError {
    fn from(err: git2::Error) -> Self {
        GitError::Git(err.message().to_string())
    }
}

/// Build a path from raw pathname bytes without requiring valid UTF-8.
///
/// libgit2 reports paths as bytes; on Unix an `OsStr` holds arbitrary byte
/// sequences, so non-UTF-8 names survive end to end. Lossy conversion is
/// only a fallback for non-Unix targets, where such names cannot be
/// represented faithfully anyway.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Expand a leading `~/` against `$HOME`; other paths pass through.
pub(crate) fn expand_home(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    path.to_path_buf()
}

/// Read a string config value when present (absence is not an error).
pub(crate) fn config_string(repo: &git2::Repository, name: &str) -> Option<String> {
    repo.config().ok()?.get_string(name).ok()
}

/// Read a boolean config value when present (absence is not an error).
pub(crate) fn config_bool(repo: &git2::Repository, name: &str) -> Option<bool> {
    repo.config().ok()?.get_bool(name).ok()
}

/// The configured comment character (`core.commentChar`, default `#`).
pub(crate) fn comment_char(repo: &git2::Repository) -> u8 {
    config_string(repo, "core.commentChar")
        .and_then(|value| value.chars().next())
        .map(|c| if c.is_ascii() { c as u8 } else { b'#' })
        .unwrap_or(b'#')
}

/// Lexically reject a repository-relative path that could escape the
/// worktree: absolute paths and any `..`, root, or prefix component.
pub(crate) fn validate_rel_path(rel_path: &Path) -> Result<()> {
    if rel_path.is_absolute() {
        return Err(anyhow::anyhow!(
            "path {} escapes the repository",
            rel_path.display()
        ));
    }
    for component in rel_path.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(anyhow::anyhow!(
                "path {} escapes the repository",
                rel_path.display()
            ));
        }
    }
    Ok(())
}

/// Resolve `rel_path` inside `repo_path`, requiring containment after
/// canonicalization: the canonical parent directory must stay within
/// the canonical repository root, so symlinked parents escaping the
/// worktree are rejected. The parent directory must already exist;
/// callers that create directories use [`resolve_inside_repo_for_save`].
pub(crate) fn resolve_inside_repo(repo_path: &Path, rel_path: &Path) -> Result<PathBuf> {
    validate_rel_path(rel_path)?;
    let file_name = rel_path
        .file_name()
        .with_context(|| format!("invalid repository-relative path {}", rel_path.display()))?;
    let repo_root = std::fs::canonicalize(repo_path)
        .with_context(|| format!("cannot resolve repository path {}", repo_path.display()))?;
    let joined = repo_path.join(rel_path);
    let parent = joined.parent().unwrap_or(repo_path);
    let parent = if parent.as_os_str().is_empty() {
        repo_path
    } else {
        parent
    };
    let parent_canonical = std::fs::canonicalize(parent)
        .with_context(|| format!("cannot read {}", rel_path.display()))?;
    if !parent_canonical.starts_with(&repo_root) {
        return Err(anyhow::anyhow!(
            "path {} escapes the repository",
            rel_path.display()
        ));
    }
    Ok(parent_canonical.join(file_name))
}

/// Resolve `rel_path` for writing: verify the deepest existing
/// ancestor stays inside the repository *before* creating missing
///parent directories, then create them and resolve with
/// [`resolve_inside_repo`]. Returns the contained absolute target.
pub(crate) fn resolve_inside_repo_for_save(repo_path: &Path, rel_path: &Path) -> Result<PathBuf> {
    validate_rel_path(rel_path)?;
    let repo_root = std::fs::canonicalize(repo_path)
        .with_context(|| format!("cannot resolve repository path {}", repo_path.display()))?;
    let joined = repo_path.join(rel_path);
    let parent = joined.parent().unwrap_or(repo_path);
    // Deepest existing ancestor must be contained before we create
    // anything through it (a symlinked ancestor may point outside).
    let mut ancestor: &Path = parent;
    while !ancestor.exists() {
        match ancestor.parent() {
            Some(next) if !next.as_os_str().is_empty() => ancestor = next,
            _ => break,
        }
    }
    let ancestor_canonical = std::fs::canonicalize(ancestor)
        .with_context(|| format!("cannot resolve parent of {}", rel_path.display()))?;
    if !ancestor_canonical.starts_with(&repo_root) {
        return Err(anyhow::anyhow!(
            "path {} escapes the repository",
            rel_path.display()
        ));
    }
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    resolve_inside_repo(repo_path, rel_path)
}

#[cfg(test)]
mod containment_tests {
    use super::{resolve_inside_repo, resolve_inside_repo_for_save, validate_rel_path};
    use crate::git::{load_text_content, save_file_content};
    use std::path::Path;

    #[test]
    fn traversal_and_absolute_paths_are_rejected() {
        assert!(validate_rel_path(Path::new("../evil.txt")).is_err());
        assert!(validate_rel_path(Path::new("a/../../evil.txt")).is_err());
        assert!(validate_rel_path(Path::new("/etc/passwd")).is_err());
        assert!(validate_rel_path(Path::new("a/b.txt")).is_ok());
        assert!(validate_rel_path(Path::new("a/./b.txt")).is_ok());
    }

    #[test]
    fn resolve_rejects_parent_traversal() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        assert!(resolve_inside_repo(dir.path(), Path::new("../evil.txt")).is_err());
        assert!(resolve_inside_repo(dir.path(), Path::new("/abs/evil.txt")).is_err());
    }

    #[test]
    fn symlinked_parent_escape_is_rejected() {
        let repo = tempfile::tempdir().expect("test tempdir must be creatable");
        let outside = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(outside.path().join("secret.txt"), "secret\n").expect("write must work");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), repo.path().join("link"))
            .expect("symlink must work");
        #[cfg(unix)]
        {
            assert!(
                resolve_inside_repo(repo.path(), Path::new("link/secret.txt")).is_err(),
                "load through a symlinked parent escaping the repo must be rejected"
            );
            assert!(
                resolve_inside_repo_for_save(repo.path(), Path::new("link/new.txt")).is_err(),
                "save through a symlinked parent escaping the repo must be rejected"
            );
            assert!(
                load_text_content(repo.path(), Path::new("link/secret.txt")).is_err(),
                "load_text_content must not read outside the repo"
            );
            assert!(
                save_file_content(repo.path(), Path::new("link/new.txt"), "x\n").is_err(),
                "save_file_content must not write outside the repo"
            );
            assert!(
                !outside.path().join("new.txt").exists(),
                "rejected save must not create the outside file"
            );
        }
    }

    #[test]
    fn nested_save_and_load_round_trip_is_unaffected() {
        let repo = tempfile::tempdir().expect("test tempdir must be creatable");
        save_file_content(repo.path(), Path::new("a/b/c.txt"), "hello\n")
            .expect("nested save must work");
        let loaded =
            load_text_content(repo.path(), Path::new("a/b/c.txt")).expect("nested load must work");
        assert_eq!(loaded, "hello\n");
        // Traversal through the public entry points is rejected too.
        assert!(save_file_content(repo.path(), Path::new("../evil.txt"), "x\n").is_err());
        assert!(load_text_content(repo.path(), Path::new("/etc/hostname")).is_err());
    }
}
