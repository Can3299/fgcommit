//! Integration tests for remote operations against a local bare
//! repository over file transport (no network, no system git binary).

use crate::git::create_commit;
use crate::git::remote::{
    PullOutcomeKind, SyncStateKind, add_remote, branch_upstream, fetch_remote, list_remotes,
    load_identity, prepare_force_push, pull_remote, push_remote, remote_snapshot, remove_remote,
    rename_remote, set_identity, sync_graph, update_remote, validate_identity,
};
use crate::git::stage::stage_file;
use std::fs;
use std::path::{Path, PathBuf};

fn configure_identity(repo: &git2::Repository) {
    let mut config = repo.config().expect("config must open");
    config
        .set_str("user.name", "Test User")
        .expect("name must set");
    config
        .set_str("user.email", "test@example.com")
        .expect("email must set");
}

fn branch_name(repo: &git2::Repository) -> String {
    // Works for unborn HEAD too: read the symbolic target directly.
    if let Ok(head) = repo.find_reference("HEAD")
        && let Ok(Some(target)) = head.symbolic_target()
        && let Some(branch) = target.strip_prefix("refs/heads/")
    {
        return branch.to_string();
    }
    repo.head()
        .ok()
        .and_then(|head| head.shorthand().ok().map(str::to_string))
        .unwrap_or_else(|| "main".to_string())
}

fn commit_file(repo_path: &Path, name: &str, content: &str, message: &str) -> String {
    fs::write(repo_path.join(name), content).expect("file must write");
    stage_file(repo_path, Path::new(name)).expect("stage must work");
    create_commit(repo_path, message, "").expect("commit must work")
}

/// Bare remote + working repo with `origin` pointing at it and one
/// pushed commit. Returns (keepalive tempdir, bare path, work path).
fn seed_pushed_repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir must be creatable");
    let bare = dir.path().join("remote.git");
    git2::Repository::init_bare(&bare).expect("bare must init");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).expect("work dir must create");
    let repo = git2::Repository::init(&work).expect("work repo must init");
    configure_identity(&repo);
    drop(repo);
    add_remote(&work, "origin", &bare.to_string_lossy(), None).expect("origin must add");
    commit_file(&work, "a.txt", "one\n", "initial");
    push_remote(&work, "origin", None, None, false, None).expect("initial push must work");
    (dir, bare, work)
}

fn bare_tip(bare: &Path, branch: &str) -> String {
    let repo = git2::Repository::open_bare(bare).expect("bare must open");
    let reference = repo
        .find_reference(&format!("refs/heads/{branch}"))
        .expect("bare branch must exist");
    reference
        .target()
        .expect("bare branch must have a tip")
        .to_string()
}

/// Seeded repo plus a second bare `upstream` remote whose `develop`
/// branch holds the first commit, with the local branch configured to
/// track `upstream/develop` in local git config
/// (`branch.<name>.remote` / `.merge`) even though `origin` exists.
/// Returns (keepalive tempdir, upstream bare path, work path, first oid).
fn seed_upstream_repo() -> (tempfile::TempDir, PathBuf, PathBuf, String) {
    let (dir, _remote_bare, work) = seed_pushed_repo();
    let upstream_bare = dir.path().join("upstream.git");
    git2::Repository::init_bare(&upstream_bare).expect("upstream bare must init");
    add_remote(&work, "upstream", &upstream_bare.to_string_lossy(), None)
        .expect("upstream must add");
    let repo = git2::Repository::open(&work).expect("work repo must open");
    let branch = branch_name(&repo);
    let first = repo
        .head()
        .expect("head must resolve")
        .target()
        .expect("head must have a tip")
        .to_string();
    let mut remote = repo.find_remote("upstream").expect("upstream must exist");
    remote
        .push(&[&format!("refs/heads/{branch}:refs/heads/develop")], None)
        .expect("seed push to upstream/develop must work");
    drop(remote);
    let mut config = repo.config().expect("config must open");
    config
        .set_str(&format!("branch.{branch}.remote"), "upstream")
        .expect("upstream remote config must set");
    config
        .set_str(&format!("branch.{branch}.merge"), "refs/heads/develop")
        .expect("upstream merge config must set");
    drop(config);
    repo.reference(
        "refs/remotes/upstream/develop",
        git2::Oid::from_str(&first).expect("first oid must parse"),
        true,
        "test seed tracking ref",
    )
    .expect("tracking ref must create");
    (dir, upstream_bare, work, first)
}

fn second_clone(dir: &Path, bare: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let repo = git2::Repository::clone(&bare.to_string_lossy(), &path)
        .expect("clone over file transport must work");
    configure_identity(&repo);
    path
}

fn push_from(repo_path: &Path) {
    let repo = git2::Repository::open(repo_path).expect("repo must open");
    let branch = branch_name(&repo);
    let mut remote = repo.find_remote("origin").expect("origin must exist");
    remote
        .push(&[&format!("refs/heads/{branch}:refs/heads/{branch}")], None)
        .expect("push from second clone must work");
}

#[test]
fn add_edit_rename_and_remove_remote() {
    let dir = tempfile::tempdir().expect("tempdir must be creatable");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).expect("work dir must create");
    git2::Repository::init(&work).expect("repo must init");

    let added =
        add_remote(&work, "upstream", "https://example.com/a.git", None).expect("add must work");
    assert_eq!(added.name, "upstream");
    assert_eq!(added.url.as_deref(), Some("https://example.com/a.git"));

    // Duplicate and invalid names are refused.
    assert!(add_remote(&work, "upstream", "https://example.com/b.git", None).is_err());
    assert!(add_remote(&work, "bad name", "https://example.com/b.git", None).is_err());
    assert!(add_remote(&work, "ok", "has spaces.git", None).is_err());

    // Edit URL + push URL, then rename through update.
    let edited = update_remote(
        &work,
        "upstream",
        Some("fork"),
        "https://example.com/fork.git",
        Some("https://push.example.com/fork.git"),
    )
    .expect("edit must work");
    assert_eq!(edited.name, "fork");
    assert_eq!(edited.url.as_deref(), Some("https://example.com/fork.git"));
    assert_eq!(
        edited.push_url.as_deref(),
        Some("https://push.example.com/fork.git")
    );

    // Standalone rename keeps URLs.
    let renamed = rename_remote(&work, "fork", "mirror").expect("rename must work");
    assert_eq!(renamed.name, "mirror");
    assert_eq!(renamed.url.as_deref(), Some("https://example.com/fork.git"));

    let names: Vec<String> = list_remotes(&work)
        .expect("list must work")
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(names, vec!["mirror".to_string()]);

    remove_remote(&work, "mirror").expect("remove must work");
    assert!(list_remotes(&work).expect("list must work").is_empty());
    assert!(remove_remote(&work, "mirror").is_err());
}

#[test]
fn sync_graph_states_and_ahead_behind_counts() {
    let (dir, _bare, work) = seed_pushed_repo();
    let repo = git2::Repository::open(&work).expect("repo must open");
    let branch = branch_name(&repo);
    drop(repo);

    let graph = sync_graph(&work, Some("origin")).expect("graph must load");
    assert_eq!(graph.state, SyncStateKind::UpToDate, "{graph:?}");
    assert_eq!(graph.ahead, 0);
    assert_eq!(graph.behind, 0);
    assert_eq!(graph.local_branch.as_deref(), Some(branch.as_str()));

    // Local-only commit: ahead by one, listed in the local lane.
    commit_file(&work, "local.txt", "local\n", "local only");
    let graph = sync_graph(&work, Some("origin")).expect("graph must load");
    assert_eq!(graph.state, SyncStateKind::Ahead, "{graph:?}");
    assert_eq!(graph.ahead, 1);
    assert_eq!(graph.behind, 0);
    assert_eq!(graph.local_only.len(), 1);
    assert_eq!(graph.local_only[0].subject, "local only");
    assert!(graph.merge_base.is_some());

    // Remote-only commit via a second clone: after fetch, diverged.
    let other = second_clone(dir.path(), &_bare, "other");
    commit_file(&other, "remote.txt", "remote\n", "remote only");
    push_from(&other);
    fetch_remote(&work, "origin", None, None).expect("fetch must work");
    let graph = sync_graph(&work, Some("origin")).expect("graph must load");
    assert_eq!(graph.state, SyncStateKind::Diverged, "{graph:?}");
    assert_eq!(graph.ahead, 1);
    assert_eq!(graph.behind, 1);
    assert_eq!(graph.remote_only.len(), 1);
    assert_eq!(graph.remote_only[0].subject, "remote only");
}

#[test]
fn sync_graph_no_remotes_and_no_remote_branch() {
    let dir = tempfile::tempdir().expect("tempdir must be creatable");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).expect("work dir must create");
    let repo = git2::Repository::init(&work).expect("repo must init");
    configure_identity(&repo);
    drop(repo);
    commit_file(&work, "a.txt", "one\n", "initial");

    let graph = sync_graph(&work, None).expect("graph must load");
    assert_eq!(graph.state, SyncStateKind::NoRemotes);

    // Remote exists but its branch was never fetched/pushed.
    let bare = dir.path().join("remote.git");
    git2::Repository::init_bare(&bare).expect("bare must init");
    add_remote(&work, "origin", &bare.to_string_lossy(), None).expect("add must work");
    let graph = sync_graph(&work, Some("origin")).expect("graph must load");
    assert_eq!(graph.state, SyncStateKind::NoRemoteBranch, "{graph:?}");
}

#[test]
fn push_sets_upstream_and_updates_bare() {
    let dir = tempfile::tempdir().expect("tempdir must be creatable");
    let bare = dir.path().join("remote.git");
    git2::Repository::init_bare(&bare).expect("bare must init");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).expect("work dir must create");
    let repo = git2::Repository::init(&work).expect("repo must init");
    configure_identity(&repo);
    let branch = branch_name(&repo);
    drop(repo);
    add_remote(&work, "origin", &bare.to_string_lossy(), None).expect("add must work");
    let local = commit_file(&work, "a.txt", "one\n", "initial");

    let outcome = push_remote(&work, "origin", None, None, false, None).expect("push must work");
    assert!(outcome.set_upstream, "first push must set upstream");
    assert_eq!(bare_tip(&bare, &branch), local);

    let repo = git2::Repository::open(&work).expect("repo must open");
    let local_branch = repo
        .find_branch(&branch, git2::BranchType::Local)
        .expect("branch must exist");
    let upstream = local_branch.upstream().expect("upstream must be set");
    assert_eq!(
        upstream.get().shorthand().ok(),
        Some(format!("origin/{branch}").as_str())
    );

    // Second push reports no upstream change.
    commit_file(&work, "b.txt", "two\n", "second");
    let outcome =
        push_remote(&work, "origin", None, None, false, None).expect("second push must work");
    assert!(!outcome.set_upstream);
}

#[test]
fn pull_fast_forwards_to_new_remote_commit() {
    let (dir, bare, work) = seed_pushed_repo();
    let other = second_clone(dir.path(), &bare, "other");
    commit_file(&other, "remote.txt", "from remote\n", "remote advance");
    push_from(&other);

    let outcome = pull_remote(&work, "origin", None, None).expect("pull must work");
    assert_eq!(
        outcome.kind,
        crate::git::remote::PullOutcomeKind::FastForward
    );
    let content = fs::read_to_string(work.join("remote.txt")).expect("pulled file must exist");
    assert_eq!(content, "from remote\n");
    let graph = sync_graph(&work, Some("origin")).expect("graph must load");
    assert_eq!(graph.state, SyncStateKind::UpToDate);
}

#[test]
fn pull_diverged_creates_merge_commit() {
    let (dir, bare, work) = seed_pushed_repo();
    let other = second_clone(dir.path(), &bare, "other");
    commit_file(&other, "remote.txt", "remote side\n", "remote change");
    push_from(&other);
    // Local diverges on a different file (clean merge).
    commit_file(&work, "local.txt", "local side\n", "local change");

    let outcome = pull_remote(&work, "origin", None, None).expect("pull must work");
    assert_eq!(
        outcome.kind,
        crate::git::remote::PullOutcomeKind::MergeCommit
    );
    assert!(outcome.oid.is_some());
    assert_eq!(
        fs::read_to_string(work.join("remote.txt")).expect("remote file must exist"),
        "remote side\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("local.txt")).expect("local file must exist"),
        "local side\n"
    );
    let repo = git2::Repository::open(&work).expect("repo must open");
    let head = repo.head().expect("head must exist");
    let commit = repo
        .find_commit(head.target().expect("head tip must exist"))
        .expect("merge commit must load");
    assert_eq!(
        commit.parent_count(),
        2,
        "merge commit must have two parents"
    );
    let graph = sync_graph(&work, Some("origin")).expect("graph must load");
    assert_eq!(graph.ahead, 2, "local change plus merge commit: {graph:?}");
    assert_eq!(graph.behind, 0);
}

#[test]
fn pull_refuses_dirty_tracked_and_detached() {
    let (_dir, _bare, work) = seed_pushed_repo();
    // Dirty tracked file blocks pull.
    fs::write(work.join("a.txt"), "dirty\n").expect("dirty write must work");
    let err = pull_remote(&work, "origin", None, None).expect_err("dirty pull must refuse");
    assert!(
        err.to_string().contains("uncommitted"),
        "unexpected error: {err:#}"
    );

    // Restore, then detach HEAD: pull must refuse as well.
    fs::write(work.join("a.txt"), "one\n").expect("restore must work");
    let repo = git2::Repository::open(&work).expect("repo must open");
    let head_oid = repo
        .head()
        .expect("head must exist")
        .target()
        .expect("tip must exist");
    repo.set_head_detached(head_oid).expect("detach must work");
    drop(repo);
    let err = pull_remote(&work, "origin", None, None).expect_err("detached pull must refuse");
    assert!(
        err.to_string().contains("detached"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn force_push_guard_aborts_when_remote_moved() {
    let (dir, bare, work) = seed_pushed_repo();
    let repo = git2::Repository::open(&work).expect("repo must open");
    let branch = branch_name(&repo);
    drop(repo);
    // Diverge locally, then let the remote move too.
    commit_file(&work, "local.txt", "local\n", "local rewrite");
    let other = second_clone(dir.path(), &bare, "other");
    commit_file(&other, "remote.txt", "remote\n", "remote move");
    push_from(&other);
    let moved_tip = bare_tip(&bare, &branch);

    let plan = prepare_force_push(&work, "origin", None, None).expect("prepare must work");
    assert_eq!(
        plan.refspec,
        format!("+refs/heads/{branch}:refs/heads/{branch}")
    );
    assert_eq!(plan.remote_tip.as_deref(), Some(moved_tip.as_str()));

    // A further remote move after confirmation must abort the push.
    commit_file(&other, "remote2.txt", "again\n", "remote moves again");
    push_from(&other);
    let newer_tip = bare_tip(&bare, &branch);
    let err = push_remote(
        &work,
        "origin",
        None,
        None,
        true,
        Some(plan.remote_tip.clone()),
    )
    .expect_err("stale lease must abort");
    assert!(
        err.to_string().contains("moved"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        bare_tip(&bare, &branch),
        newer_tip,
        "bare must be unchanged"
    );

    // With the fresh tip the guarded force push succeeds.
    let plan = prepare_force_push(&work, "origin", None, None).expect("prepare must work");
    let local_head = {
        let repo = git2::Repository::open(&work).expect("repo must open");
        repo.head()
            .expect("head must exist")
            .target()
            .expect("tip must exist")
            .to_string()
    };
    push_remote(
        &work,
        "origin",
        None,
        None,
        true,
        Some(plan.remote_tip.clone()),
    )
    .expect("guarded force push must work");
    assert_eq!(bare_tip(&bare, &branch), local_head);
}

#[test]
fn remote_snapshot_defaults_to_origin() {
    let (_dir, _bare, work) = seed_pushed_repo();
    let snapshot = remote_snapshot(&work, None).expect("snapshot must load");
    assert_eq!(snapshot.effective_remote.as_deref(), Some("origin"));
    assert_eq!(snapshot.sync.state, SyncStateKind::UpToDate);
    assert_eq!(snapshot.identity.name.as_deref(), Some("Test User"));
    assert!(!snapshot.has_credential_helper);
}

#[test]
fn set_identity_overwrites_repo_identity() {
    let (_dir, _bare, work) = seed_pushed_repo();
    let stored =
        set_identity(&work, "  Jane Doe  ", "jane@example.com").expect("identity must save");
    assert_eq!(stored.name.as_deref(), Some("Jane Doe"));
    assert_eq!(stored.email.as_deref(), Some("jane@example.com"));
    let loaded = load_identity(&work).expect("identity must load");
    assert_eq!(loaded, stored);
    // The second switch replaces the first.
    set_identity(&work, "John Smith", "john@example.com").expect("second save must work");
    let loaded = load_identity(&work).expect("identity must reload");
    assert_eq!(loaded.name.as_deref(), Some("John Smith"));
    assert_eq!(loaded.email.as_deref(), Some("john@example.com"));
}

#[test]
fn validate_identity_rejects_empty_and_malformed_values() {
    assert!(validate_identity("", "jane@example.com").is_err());
    assert!(validate_identity("   ", "jane@example.com").is_err());
    assert!(validate_identity("Jane", "").is_err());
    assert!(validate_identity("Jane", "jane doe@example.com").is_err());
    assert!(validate_identity("Jane", "@example.com").is_err());
    assert!(validate_identity("Jane", "jane@").is_err());
    assert!(validate_identity("Jane\tDoe", "jane@example.com").is_err());
    assert_eq!(
        validate_identity("  Jane Doe ", " jane@example.com ").expect("valid must pass"),
        ("Jane Doe".to_string(), "jane@example.com".to_string())
    );
}

#[test]
fn snapshot_and_graph_follow_branch_upstream_config() {
    let (_dir, _upstream_bare, work, _first) = seed_upstream_repo();
    let upstream = branch_upstream(&work)
        .expect("upstream lookup must work")
        .expect("upstream must be configured");
    assert_eq!(upstream.remote_name, "upstream");
    assert_eq!(upstream.remote_branch, "develop");

    // No explicit selection: the configured upstream wins over `origin`.
    let snapshot = remote_snapshot(&work, None).expect("snapshot must load");
    assert_eq!(snapshot.effective_remote.as_deref(), Some("upstream"));
    assert_eq!(
        snapshot.sync.remote_ref.as_deref(),
        Some("refs/remotes/upstream/develop")
    );
    assert_eq!(snapshot.sync.state, SyncStateKind::UpToDate);

    // An explicit selection still wins over the configured upstream.
    let snapshot = remote_snapshot(&work, Some("origin")).expect("snapshot must load");
    assert_eq!(snapshot.effective_remote.as_deref(), Some("origin"));

    let graph = sync_graph(&work, Some("upstream")).expect("graph must load");
    assert_eq!(
        graph.remote_ref.as_deref(),
        Some("refs/remotes/upstream/develop")
    );
}

#[test]
fn push_uses_upstream_remote_branch_from_local_config() {
    let (_dir, upstream_bare, work, _first) = seed_upstream_repo();
    let second = commit_file(&work, "a.txt", "two\n", "second");
    push_remote(&work, "upstream", None, None, false, None).expect("push must work");
    // The tip landed on upstream's `develop`, not a same-named branch.
    assert_eq!(bare_tip(&upstream_bare, "develop"), second);
    let bare = git2::Repository::open_bare(&upstream_bare).expect("upstream bare must open");
    assert!(
        bare.find_reference("refs/heads/main").is_err(),
        "no same-named branch may be created on upstream"
    );
    let repo = git2::Repository::open(&work).expect("work repo must open");
    let tracking = repo
        .find_reference("refs/remotes/upstream/develop")
        .expect("tracking ref must exist")
        .target()
        .expect("tracking ref must have a tip")
        .to_string();
    assert_eq!(tracking, second);
}

#[test]
fn pull_fetches_upstream_branch_from_local_config() {
    let (_dir, _upstream_bare, work, first) = seed_upstream_repo();
    let second = commit_file(&work, "a.txt", "two\n", "second");
    // Advance only upstream/develop to the second commit. Pushing from
    // the work repo transfers the object to the bare upstream; setting
    // the ref directly would fail because the bare repo does not have
    // the second commit yet.
    {
        let repo = git2::Repository::open(&work).expect("work repo must open");
        let branch = branch_name(&repo);
        let mut remote = repo.find_remote("upstream").expect("upstream must exist");
        remote
            .push(&[&format!("refs/heads/{branch}:refs/heads/develop")], None)
            .expect("advance upstream/develop must work");
    }
    // ...and rewind the local branch to the first commit, clean.
    let repo = git2::Repository::open(&work).expect("work repo must open");
    let first_commit = repo
        .find_commit(git2::Oid::from_str(&first).expect("first oid must parse"))
        .expect("first commit must resolve");
    repo.reset(first_commit.as_object(), git2::ResetType::Hard, None)
        .expect("local reset must work");
    drop(first_commit);
    drop(repo);

    let outcome = pull_remote(&work, "upstream", None, None).expect("pull must work");
    assert_eq!(outcome.kind, PullOutcomeKind::FastForward);
    let repo = git2::Repository::open(&work).expect("work repo must open");
    let head = repo
        .head()
        .expect("head must resolve")
        .target()
        .expect("head must have a tip")
        .to_string();
    assert_eq!(head, second);
    assert_eq!(
        fs::read_to_string(work.join("a.txt")).expect("worktree file must read"),
        "two\n"
    );
}
