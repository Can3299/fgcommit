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

/// Where HEAD points: a named branch, a detached commit, or an unborn
/// branch (named, but with no commit yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadKind {
    /// Attached to a branch with a commit.
    Branch(String),
    /// Detached at the given commit id.
    Detached(String),
    /// Unborn branch (no commits yet).
    Unborn(String),
}

impl HeadKind {
    pub fn is_detached(&self) -> bool {
        matches!(self, HeadKind::Detached(_))
    }
}

/// Repository operation state as reported by `Repository::state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoStateKind {
    Clean,
    Merge,
    Revert,
    RevertSequence,
    CherryPick,
    CherryPickSequence,
    Bisect,
    Rebase,
    RebaseInteractive,
    RebaseMerge,
    ApplyMailbox,
    ApplyMailboxOrRebase,
}

impl RepoStateKind {
    pub fn is_merge(&self) -> bool {
        matches!(self, RepoStateKind::Merge)
    }

    /// Short human label for banners.
    pub fn label(self) -> &'static str {
        match self {
            RepoStateKind::Clean => "clean",
            RepoStateKind::Merge => "merge in progress",
            RepoStateKind::Revert => "revert in progress",
            RepoStateKind::RevertSequence => "revert in progress",
            RepoStateKind::CherryPick => "cherry-pick in progress",
            RepoStateKind::CherryPickSequence => "cherry-pick in progress",
            RepoStateKind::Bisect => "bisect in progress",
            RepoStateKind::Rebase => "rebase in progress",
            RepoStateKind::RebaseInteractive => "rebase in progress",
            RepoStateKind::RebaseMerge => "rebase in progress",
            RepoStateKind::ApplyMailbox => "apply in progress",
            RepoStateKind::ApplyMailboxOrRebase => "apply in progress",
        }
    }
}

/// Snapshot of repository facts the UI renders banners and commit
/// options from. Loaded alongside status; cheap config/ref reads only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub head: HeadKind,
    pub state: RepoStateKind,
    /// `MERGE_HEAD` commit id while a merge is in progress.
    pub merge_head: Option<String>,
    /// Prepared merge message (`MERGE_MSG`) while merging.
    pub merge_message: Option<String>,
    /// Whether `commit.gpgsign` asks for signing by default.
    pub signing_configured: bool,
}

impl RepoInfo {
    pub fn is_detached(&self) -> bool {
        self.head.is_detached()
    }

    pub fn is_merging(&self) -> bool {
        self.state.is_merge()
    }
}

fn map_state(state: git2::RepositoryState) -> RepoStateKind {
    use git2::RepositoryState as S;
    match state {
        S::Clean => RepoStateKind::Clean,
        S::Merge => RepoStateKind::Merge,
        S::Revert => RepoStateKind::Revert,
        S::RevertSequence => RepoStateKind::RevertSequence,
        S::CherryPick => RepoStateKind::CherryPick,
        S::CherryPickSequence => RepoStateKind::CherryPickSequence,
        S::Bisect => RepoStateKind::Bisect,
        S::Rebase => RepoStateKind::Rebase,
        S::RebaseInteractive => RepoStateKind::RebaseInteractive,
        S::RebaseMerge => RepoStateKind::RebaseMerge,
        S::ApplyMailbox => RepoStateKind::ApplyMailbox,
        S::ApplyMailboxOrRebase => RepoStateKind::ApplyMailboxOrRebase,
    }
}

/// Load the `RepoInfo` snapshot for `repo_path`.
pub fn load_repo_info(repo_path: &Path) -> Result<RepoInfo> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let head = match repo.head() {
        Ok(reference) => {
            let shorthand = reference.shorthand().unwrap_or("HEAD").to_string();
            let detached = repo.head_detached().unwrap_or(false);
            match reference.target() {
                // `reference.target()` is `None` for a symbolic ref to an
                // unborn branch.
                Some(oid) if detached => HeadKind::Detached(oid.to_string()),
                Some(_) => HeadKind::Branch(shorthand),
                None => HeadKind::Unborn(shorthand),
            }
        }
        Err(_) => match repo.find_reference("HEAD") {
            Ok(reference) => HeadKind::Unborn(
                reference
                    .symbolic_target()
                    .ok()
                    .flatten()
                    .and_then(|target| target.strip_prefix("refs/heads/"))
                    .map(str::to_string)
                    .unwrap_or_else(|| "HEAD".to_string()),
            ),
            Err(_) => HeadKind::Unborn("HEAD".to_string()),
        },
    };

    let merge_head = repo
        .find_reference("MERGE_HEAD")
        .ok()
        .and_then(|reference| reference.target())
        .map(|oid| oid.to_string());

    let merge_message = repo
        .message()
        .ok()
        .map(|message| message.trim().to_string())
        .filter(|message| !message.is_empty());

    Ok(RepoInfo {
        head,
        state: map_state(repo.state()),
        merge_head,
        merge_message,
        signing_configured: crate::git::config_bool(&repo, "commit.gpgsign").unwrap_or(false),
    })
}

/// Create a branch at the current detached HEAD and attach to it.
///
/// This is the recovery action offered by the detached-HEAD warning so a
/// commit made while detached is not stranded.
pub fn create_branch_at_head(repo_path: &Path, branch_name: &str) -> Result<String> {
    let name = branch_name.trim();
    if name.is_empty() {
        return Err(anyhow::anyhow!("branch name is empty"));
    }
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let oid = repo
        .head()
        .context("failed to read HEAD")?
        .target()
        .context("HEAD has no target commit")?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("failed to resolve HEAD commit {oid}"))?;
    let branch = repo
        .branch(name, &commit, false)
        .with_context(|| format!("failed to create branch {name}"))?;
    repo.set_head(branch.get().name().unwrap_or(name))
        .with_context(|| format!("failed to attach HEAD to {name}"))?;
    let short: String = oid.to_string().chars().take(8).collect();
    Ok(format!("Created branch {name} at {short}."))
}

/// Abort an in-progress merge, restoring index and workdir to HEAD.
///
/// Equivalent to `git merge --abort`: a hard reset to HEAD (which clears
/// conflict stages and merged-in files) followed by state cleanup.
/// Untracked files pre-dating the merge are left alone.
pub fn abort_merge(repo_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    if repo.state() != git2::RepositoryState::Merge {
        return Err(anyhow::anyhow!("no merge in progress to abort"));
    }
    let head_oid = repo
        .head()
        .context("failed to read HEAD")?
        .target()
        .context("HEAD has no target commit")?;
    let head = repo
        .find_object(head_oid, None)
        .with_context(|| format!("failed to resolve HEAD commit {head_oid}"))?;
    repo.reset(&head, git2::ResetType::Hard, None)
        .context("failed to reset to HEAD while aborting merge")?;
    crate::git::filter::smudge_all_index_files(repo_path)?;
    repo.cleanup_state()
        .context("failed to clear merge state")?;
    Ok(())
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
    // Restored blobs are pointer-form for filtered files; smudge them
    // back to workdir form.
    crate::git::filter::smudge_all_index_files(repo_path)?;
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
/// Discard a submodule pointer change: reset the parent index entry
/// to HEAD and check the recorded commit out inside the submodule.
/// The submodule workdir is never deleted by parent-repo discards.
fn discard_submodule(repo_path: &Path, file: &FileStatus) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let head_oid = repo
        .head()
        .context("failed to read HEAD")?
        .target()
        .context("HEAD has no target commit")?;
    let head_object = repo
        .find_object(head_oid, None)
        .with_context(|| format!("failed to resolve HEAD commit {head_oid}"))?;
    let head_tree = head_object
        .peel_to_tree()
        .context("failed to resolve HEAD tree")?;
    let recorded = head_tree
        .get_path(&file.path)
        .with_context(|| format!("{} is not recorded in HEAD", file.path.display()))?
        .id();

    repo.reset_default(Some(&head_object), [&file.path])
        .with_context(|| {
            format!(
                "failed to reset submodule {} in the index",
                file.path.display()
            )
        })?;

    let nested_path = crate::git::resolve_inside_repo(repo_path, &file.path)
        .unwrap_or_else(|_| repo_path.join(&file.path));
    let nested = Repository::open(&nested_path).with_context(|| {
        format!(
            "submodule {} is not initialized; reset its pointer only",
            file.path.display()
        )
    })?;
    let commit = nested
        .find_commit(recorded)
        .with_context(|| format!("failed to resolve recorded submodule commit {recorded}"))?;
    let mut builder = CheckoutBuilder::new();
    builder.force();
    nested
        .checkout_tree(commit.as_object(), Some(&mut builder))
        .with_context(|| {
            format!(
                "failed to check out recorded commit in {}",
                file.path.display()
            )
        })?;
    nested
        .set_head_detached(recorded)
        .with_context(|| format!("failed to move submodule HEAD in {}", file.path.display()))?;
    Ok(())
}

pub fn discard_status(repo_path: &Path, file: &FileStatus) -> Result<()> {
    if file.is_submodule() {
        return discard_submodule(repo_path, file);
    }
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
        // Restored filtered files come back in pointer form; smudge
        // them so the workdir matches what the user had on disk.
        for path in paths {
            if head_tree
                .as_ref()
                .is_some_and(|tree| tree.get_path(path).is_ok())
            {
                crate::git::filter::smudge_worktree_file(repo_path, path)?;
            }
        }
    }
    Ok(())
}

fn delete_workdir_path(repo_path: &Path, rel_path: &Path) -> Result<()> {
    crate::git::validate_rel_path(rel_path)?;
    // Parent-repo discards must never delete a submodule's worktree:
    // it is a repository of its own with its own working state.
    if let Ok(repo) = Repository::open(repo_path)
        && let Ok(submodules) = repo.submodules()
        && submodules.iter().any(|sub| sub.path() == rel_path)
    {
        return Err(anyhow::anyhow!(
            "refusing to delete submodule {} as part of a parent-repo discard",
            rel_path.display()
        ));
    }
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
