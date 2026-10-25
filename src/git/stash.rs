//! Stash operations backed exclusively by `git2`.
//!
//! The default stash message follows the git convention
//! (`WIP on <branch>: <short HEAD> <subject>`). Custom messages are
//! normalized to a single trimmed line; an empty message falls back to the
//! generated WIP message.

use anyhow::{Context, Result};
use git2::{Repository, StashApplyOptions, StashFlags};
use std::cell::RefCell;
use std::path::Path;

/// One entry of the stash list (`stash@{index}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    /// Position in the stash list (`stash@{index}`).
    pub index: usize,
    /// Stash message (first line of the stash commit message).
    pub message: String,
    /// Full stash commit id.
    pub oid: String,
}

/// Short id (first 8 characters) of a commit id.
fn short_of(oid_hex: &str) -> String {
    oid_hex.chars().take(8).collect()
}

/// Build the default git-style WIP stash message for the repository.
fn default_wip_message(repo: &Repository) -> String {
    let branch = repo
        .head()
        .ok()
        .and_then(|head| {
            if head.is_branch() {
                head.shorthand().ok().map(str::to_string)
            } else {
                None
            }
        })
        .unwrap_or_else(|| "HEAD".to_string());
    let (short, subject) = repo
        .head()
        .ok()
        .and_then(|head| head.target())
        .and_then(|oid| repo.find_commit(oid).ok())
        .map(|commit| {
            let id = short_of(&commit.id().to_string());
            let title: String = commit
                .message()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(60)
                .collect();
            (id, title)
        })
        .unwrap_or_else(|| ("00000000".to_string(), String::new()));
    if subject.is_empty() {
        format!("WIP on {branch}: {short}")
    } else {
        format!("WIP on {branch}: {short} {subject}")
    }
}

/// Normalize a user supplied stash message to git conventions.
///
/// Only the first line is kept, surrounding whitespace is removed and the
/// length is bounded. Returns `None` when no usable message remains, so the
/// caller can fall back to the generated WIP message.
fn normalize_message(message: Option<&str>) -> Option<String> {
    const MAX_MESSAGE_CHARS: usize = 120;
    let first: String = message
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(MAX_MESSAGE_CHARS)
        .collect();
    if first.is_empty() { None } else { Some(first) }
}

fn signature_for(repo: &Repository) -> Result<git2::Signature<'static>> {
    let (name, email) = match repo.signature() {
        Ok(signature) => (
            signature.name().unwrap_or("FGCommit User").to_string(),
            signature
                .email()
                .unwrap_or("fgcommit@localhost")
                .to_string(),
        ),
        Err(_) => (
            "FGCommit User".to_string(),
            "fgcommit@localhost".to_string(),
        ),
    };
    git2::Signature::now(&name, &email).context("failed to build stash signature")
}

fn is_clean(repo: &Repository) -> Result<bool> {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .include_ignored(false)
        .include_unmodified(false);
    let statuses = repo
        .statuses(Some(&mut opts))
        .context("failed to read working copy status")?;
    Ok(statuses.is_empty())
}

/// Stash current changes with a git-standard message.
///
/// `message` is optional: `None`/empty delegates to libgit2, which generates
/// the git default (`WIP on <branch>: ...`). Returns a short human-readable
/// summary with the stored message.
pub fn stash_push(
    repo_path: &Path,
    message: Option<&str>,
    include_untracked: bool,
) -> Result<String> {
    let mut repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    if is_clean(&repo)? {
        return Err(anyhow::anyhow!("nothing to stash"));
    }
    let custom = normalize_message(message);
    let signature = signature_for(&repo)?;
    let flags = if include_untracked {
        StashFlags::INCLUDE_UNTRACKED
    } else {
        StashFlags::empty()
    };
    let _oid = match custom.as_deref() {
        Some(text) => repo
            .stash_save(&signature, text, Some(flags))
            .context("failed to stash changes")?,
        None => repo
            .stash_save2(&signature, None, Some(flags))
            .context("failed to stash changes")?,
    };
    let stored = list_stashes(repo_path)
        .ok()
        .and_then(|entries| entries.first().map(|entry| entry.message.clone()))
        .unwrap_or_else(|| custom.unwrap_or_else(|| default_wip_message(&repo)));
    Ok(format!("Stashed changes: {stored}."))
}

/// List stashes newest first (`stash@{0}` first).
pub fn list_stashes(repo_path: &Path) -> Result<Vec<StashEntry>> {
    let mut repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let entries = RefCell::new(Vec::new());
    repo.stash_foreach(|index, message, oid| {
        let mut entries = entries.borrow_mut();
        entries.push(StashEntry {
            index,
            message: message.to_string(),
            oid: oid.to_string(),
        });
        true
    })
    .context("failed to list stashes")?;
    Ok(entries.into_inner())
}

/// Message of `stash@{index}`, used for pop/drop confirmations.
fn message_of(repo_path: &Path, index: usize) -> String {
    list_stashes(repo_path).map_or(String::new(), |entries| {
        entries
            .iter()
            .find(|entry| entry.index == index)
            .map_or(String::new(), |entry| entry.message.clone())
    })
}

/// Pop `stash@{index}` and drop it from the list on success.
pub fn pop_stash(repo_path: &Path, index: usize) -> Result<String> {
    let label = message_of(repo_path, index);
    let mut repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let mut opts = StashApplyOptions::new();
    opts.reinstantiate_index();
    repo.stash_pop(index, Some(&mut opts))
        .with_context(|| format!("failed to restore stash #{index}"))?;
    if label.is_empty() {
        Ok(format!("Restored stash #{index}."))
    } else {
        Ok(format!("Restored stash #{index}: {label}."))
    }
}

/// Drop `stash@{index}` without applying it.
pub fn drop_stash(repo_path: &Path, index: usize) -> Result<String> {
    let mut repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    repo.stash_drop(index)
        .with_context(|| format!("failed to delete stash #{index}"))?;
    Ok(format!("Deleted stash #{index}."))
}

#[cfg(test)]
mod tests {
    use super::{
        default_wip_message, drop_stash, list_stashes, normalize_message, pop_stash, stash_push,
    };
    use std::path::Path;

    fn fixture_with_commit() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        git2::Repository::init(dir.path()).expect("test repo must init");
        std::fs::write(dir.path().join("a.txt"), "one\n").expect("write must work");
        crate::git::stage::stage_file(dir.path(), Path::new("a.txt")).expect("stage must work");
        crate::git::create_commit(dir.path(), "initial subject", "").expect("commit must work");
        dir
    }

    #[test]
    fn normalize_prefers_first_trimmed_line() {
        assert_eq!(normalize_message(None), None);
        assert_eq!(normalize_message(Some("   ")), None);
        assert_eq!(
            normalize_message(Some("  custom message  ")),
            Some("custom message".to_string())
        );
        assert_eq!(
            normalize_message(Some("first\nsecond")),
            Some("first".to_string())
        );
    }

    #[test]
    fn default_message_matches_git_convention() {
        let dir = fixture_with_commit();
        let repo = git2::Repository::open(dir.path()).expect("repo must open");
        let message = default_wip_message(&repo);
        assert!(message.starts_with("WIP on "), "{message}");
        assert!(message.contains("initial subject"), "{message}");
    }

    #[test]
    fn push_pop_roundtrip_restores_content() {
        let dir = fixture_with_commit();
        std::fs::write(dir.path().join("a.txt"), "changed\n").expect("write must work");
        let info = stash_push(dir.path(), Some("my stash"), true).expect("stash push must work");
        assert!(info.contains("my stash"), "{info}");
        assert!(
            crate::git::load_status(dir.path())
                .expect("status must load")
                .is_empty(),
            "tree must be clean after stash"
        );
        let entries = list_stashes(dir.path()).expect("list must work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].index, 0);
        assert!(
            entries[0].message.contains("my stash"),
            "{}",
            entries[0].message
        );
        pop_stash(dir.path(), 0).expect("pop must work");
        assert!(
            list_stashes(dir.path()).expect("list must work").is_empty(),
            "pop removes the entry"
        );
        let content = std::fs::read_to_string(dir.path().join("a.txt")).expect("read must work");
        assert_eq!(content, "changed\n");
    }

    #[test]
    fn push_without_message_generates_wip() {
        let dir = fixture_with_commit();
        std::fs::write(dir.path().join("a.txt"), "changed\n").expect("write must work");
        stash_push(dir.path(), None, true).expect("stash push must work");
        let entries = list_stashes(dir.path()).expect("list must work");
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0].message.contains("WIP on "),
            "{}",
            entries[0].message
        );
    }

    #[test]
    fn push_refuses_clean_tree_and_pop_refuses_empty_list() {
        let dir = fixture_with_commit();
        assert!(stash_push(dir.path(), None, true).is_err());
        assert!(pop_stash(dir.path(), 0).is_err());
    }

    #[test]
    fn drop_removes_entry_without_restoring() {
        let dir = fixture_with_commit();
        std::fs::write(dir.path().join("a.txt"), "changed\n").expect("write must work");
        stash_push(dir.path(), Some("drop me"), true).expect("stash push must work");
        drop_stash(dir.path(), 0).expect("drop must work");
        assert!(list_stashes(dir.path()).expect("list must work").is_empty());
        let content = std::fs::read_to_string(dir.path().join("a.txt")).expect("read must work");
        assert_eq!(content, "one\n", "drop must not restore stashed content");
    }
}
