//! End-to-end workflow tests against a temporary real repository.
//!
//! These tests drive the public `git` layer (status → stage → diff →
//! commit → discard) using `git2` itself to create the fixture repo, so no
//! system `git` binary is involved.

use crate::git::diff::load_file_content;
use crate::git::repository::{discard_file, discard_status};
use crate::git::stage::{stage_file, stage_status, unstage_file, unstage_status};
use crate::git::{
    CommitOptions, ConflictSide, DiffMode, FileChangeKind, HeadKind, LineSelection, RepoStateKind,
    abort_merge, create_branch_at_head, create_commit, create_commit_with_options,
    discard_all_changes, load_commit_details, load_commit_template, load_diff, load_diff_with_mode,
    load_history, load_repo_info, load_status, resolve_conflict, save_file_content,
    soft_undo_last_commit, split_title_body, stage_selected_lines,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

fn init_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("test tempdir must be creatable");
    let repo_path = dir.path().to_path_buf();
    git2::Repository::init(&repo_path).expect("test repo must init");
    (dir, repo_path)
}

fn write_file(repo: &Path, name: &str, content: &str) {
    let path = repo.join(name);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&path, content).expect("test file must be writable");
}

#[test]
fn untracked_file_appears_in_status() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "hello.txt", "hello\n");

    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, PathBuf::from("hello.txt"));
    assert_eq!(files[0].kind, FileChangeKind::Untracked);
    assert!(!files[0].staged);
    assert!(files[0].unstaged);
}

#[test]
fn stage_commit_modify_diff_discard_cycle() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "notes.txt", "line one\n");

    // Stage + commit (first commit on empty HEAD must work).
    stage_file(&repo, Path::new("notes.txt")).expect("stage must work");
    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert!(files[0].staged);

    let id = create_commit(&repo, "initial commit", "body here").expect("commit must work");
    assert!(!id.is_empty());
    let files = load_status(&repo).expect("status must load");
    assert!(files.is_empty(), "clean after commit");

    // Modify -> unstaged modified + non-empty diff.
    write_file(&repo, "notes.txt", "line one\nline two\n");
    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].kind, FileChangeKind::Modified);
    assert!(!files[0].staged && files[0].unstaged);

    let diff = load_diff(&repo, None, Path::new("notes.txt")).expect("diff must load");
    assert!(
        diff.iter()
            .any(|l| matches!(l.kind, crate::git::DiffLineKind::Added))
    );

    // Stage then unstage.
    stage_file(&repo, Path::new("notes.txt")).expect("stage must work");
    let files = load_status(&repo).expect("status must load");
    assert!(files[0].staged);
    unstage_file(&repo, Path::new("notes.txt")).expect("unstage must work");
    let files = load_status(&repo).expect("status must load");
    assert!(!files[0].staged && files[0].unstaged);

    // Edit via save_file_content, then discard everything.
    save_file_content(&repo, Path::new("notes.txt"), "completely different\n")
        .expect("save must work");
    let content = load_file_content(&repo, Path::new("notes.txt")).expect("load must work");
    assert_eq!(content, "completely different\n");
    discard_all_changes(&repo).expect("discard must work");
    let files = load_status(&repo).expect("status must load");
    assert!(files.is_empty(), "clean after discard");
    let content = load_file_content(&repo, Path::new("notes.txt")).expect("load must work");
    assert_eq!(content, "line one\n", "discard restores HEAD content");
}

#[test]
fn inline_edit_save_roundtrip_preserves_file() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "code.txt", "one\ntwo\nthree\n");
    stage_file(&repo, Path::new("code.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    write_file(&repo, "code.txt", "one\nTWO\nthree\n");
    let diff = load_diff(&repo, None, Path::new("code.txt")).expect("diff must load");
    let content =
        crate::git::load_text_content(&repo, Path::new("code.txt")).expect("load must work");
    let (base, final_newline) = crate::git::split_content_lines(&content);
    assert!(crate::git::diff_covers_base(&diff, base.len()));

    // Unedited model round-trips byte-identically.
    let clean = crate::git::render_inline_save(
        &base,
        &HashMap::new(),
        &HashSet::new(),
        &HashMap::new(),
        final_newline,
    );
    assert_eq!(clean, "one\nTWO\nthree\n");

    // Edited model saves only the intended line.
    let overrides = HashMap::from([(1, "TWO edited".to_string())]);
    let rendered = crate::git::render_inline_save(
        &base,
        &overrides,
        &HashSet::new(),
        &HashMap::new(),
        final_newline,
    );
    save_file_content(&repo, Path::new("code.txt"), &rendered).expect("save must work");
    let back = crate::git::load_text_content(&repo, Path::new("code.txt")).expect("load must work");
    assert_eq!(back, "one\nTWO edited\nthree\n");
}

#[test]
fn commit_rejects_empty_title_and_empty_index() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "a.txt", "x\n");
    stage_file(&repo, Path::new("a.txt")).expect("stage must work");

    let err = create_commit(&repo, "   ", "").expect_err("empty title must fail");
    assert!(err.to_string().contains("empty"));

    // Valid commit, then committing again with clean tree must fail.
    create_commit(&repo, "first", "").expect("first commit must work");
    let err = create_commit(&repo, "second", "").expect_err("empty commit must fail");
    assert!(err.to_string().contains("staged"));
}

#[test]
fn deleted_file_can_be_staged() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "gone.txt", "bye\n");
    stage_file(&repo, Path::new("gone.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::remove_file(repo.join("gone.txt")).expect("delete must work");
    let files = load_status(&repo).expect("status must load");
    assert_eq!(files[0].kind, FileChangeKind::Deleted);
    stage_file(&repo, Path::new("gone.txt")).expect("staging a deletion must work");
    let files = load_status(&repo).expect("status must load");
    assert!(files[0].staged);
}

#[test]
fn discard_file_restores_tracked_modification() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "notes.txt", "line one\n");
    stage_file(&repo, Path::new("notes.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    // Unstaged modification is restored to HEAD content.
    write_file(&repo, "notes.txt", "changed\n");
    discard_file(&repo, Path::new("notes.txt")).expect("discard must work");
    let files = load_status(&repo).expect("status must load");
    assert!(files.is_empty(), "clean after discard");
    let content = load_file_content(&repo, Path::new("notes.txt")).expect("load must work");
    assert_eq!(content, "line one\n");

    // Staged modification is unstaged and restored as well.
    write_file(&repo, "notes.txt", "changed again\n");
    stage_file(&repo, Path::new("notes.txt")).expect("stage must work");
    discard_file(&repo, Path::new("notes.txt")).expect("discard must work");
    let files = load_status(&repo).expect("status must load");
    assert!(files.is_empty(), "clean after staged discard");
    let content = load_file_content(&repo, Path::new("notes.txt")).expect("load must work");
    assert_eq!(content, "line one\n");
}

#[test]
fn discard_file_restores_deleted_tracked_file() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "gone.txt", "bye\n");
    stage_file(&repo, Path::new("gone.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::remove_file(repo.join("gone.txt")).expect("delete must work");
    discard_file(&repo, Path::new("gone.txt")).expect("discard must work");
    let files = load_status(&repo).expect("status must load");
    assert!(files.is_empty(), "clean after discard");
    let content = load_file_content(&repo, Path::new("gone.txt")).expect("load must work");
    assert_eq!(content, "bye\n");
}

#[test]
fn discard_file_deletes_new_files() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "base.txt", "base\n");
    stage_file(&repo, Path::new("base.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    // Untracked file is deleted from disk.
    write_file(&repo, "new.txt", "fresh\n");
    discard_file(&repo, Path::new("new.txt")).expect("discard must work");
    assert!(
        !repo.join("new.txt").exists(),
        "untracked file must be gone"
    );

    // Staged-new file is unindexed and deleted from disk.
    write_file(&repo, "staged.txt", "fresh\n");
    stage_file(&repo, Path::new("staged.txt")).expect("stage must work");
    discard_file(&repo, Path::new("staged.txt")).expect("discard must work");
    assert!(
        !repo.join("staged.txt").exists(),
        "staged file must be gone"
    );
    let files = load_status(&repo).expect("status must load");
    assert!(files.is_empty(), "clean after discard");

    // Repository without commits: discard deletes the file.
    let (_tmp2, fresh) = init_repo();
    write_file(&fresh, "solo.txt", "x\n");
    discard_file(&fresh, Path::new("solo.txt")).expect("discard must work");
    assert!(!fresh.join("solo.txt").exists(), "file must be gone");
}

#[test]
fn unstaged_rename_reports_new_path_and_old_origin() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "old.txt", "one\ntwo\nthree\n");
    stage_file(&repo, Path::new("old.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("old.txt"), repo.join("new.txt")).expect("rename must work");
    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert_eq!(file.kind, FileChangeKind::Renamed);
    assert_eq!(file.path, PathBuf::from("new.txt"));
    assert_eq!(file.old_path(), Some(Path::new("old.txt")));
    assert!(!file.staged);
    assert!(file.unstaged);

    let diff = load_diff(&repo, file.old_path(), &file.path).expect("diff must load");
    assert!(
        diff.iter()
            .filter(|line| line.kind != crate::git::DiffLineKind::HunkHeader)
            .all(|line| line.kind == crate::git::DiffLineKind::Context),
        "an unchanged rename must not be reported as added or removed"
    );
    assert!(crate::git::diff_covers_base(&diff, 3));
}

#[test]
fn rename_diff_shows_content_changes_after_rename() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "old.txt", "one\ntwo\n");
    stage_file(&repo, Path::new("old.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("old.txt"), repo.join("new.txt")).expect("rename must work");
    write_file(&repo, "new.txt", "one\ntwo\nthree\n");
    let files = load_status(&repo).expect("status must load");
    let file = &files[0];
    assert_eq!(file.path, PathBuf::from("new.txt"));
    assert_eq!(file.old_path(), Some(Path::new("old.txt")));

    let diff = load_diff(&repo, file.old_path(), &file.path).expect("diff must load");
    assert!(
        diff.iter().any(|line| {
            line.kind == crate::git::DiffLineKind::Added && line.content == "three"
        }),
        "the appended line must be shown as added"
    );
    assert!(
        !diff
            .iter()
            .any(|line| line.kind == crate::git::DiffLineKind::Removed),
        "shared rename content must not be shown as removed"
    );
}

#[test]
fn staged_rename_commits_new_path_and_history_reports_origin() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "old.txt", "one\ntwo\n");
    stage_file(&repo, Path::new("old.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("old.txt"), repo.join("new.txt")).expect("rename must work");
    let files = load_status(&repo).expect("status must load");
    let file = files[0].clone();
    stage_status(&repo, &file).expect("stage rename must work");

    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, PathBuf::from("new.txt"));
    assert_eq!(files[0].old_path(), Some(Path::new("old.txt")));
    assert!(files[0].staged);
    assert!(!files[0].unstaged);

    create_commit(&repo, "rename", "").expect("commit must work");
    assert!(load_status(&repo).expect("status must load").is_empty());
    assert!(!repo.join("old.txt").exists());
    assert_eq!(
        load_file_content(&repo, Path::new("new.txt")).expect("new file must load"),
        "one\ntwo\n"
    );

    let history = load_history(&repo, 10).expect("history must load");
    let details = load_commit_details(&repo, &history[0].id).expect("details must load");
    assert_eq!(details.files.len(), 1);
    assert_eq!(details.files[0].path, PathBuf::from("new.txt"));
    assert_eq!(details.files[0].old_path, Some(PathBuf::from("old.txt")));
    assert_eq!(details.files[0].kind, FileChangeKind::Renamed);
}

#[test]
fn unstage_rename_restores_old_index_entry() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "old.txt", "one\ntwo\n");
    stage_file(&repo, Path::new("old.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("old.txt"), repo.join("new.txt")).expect("rename must work");
    let file = load_status(&repo).expect("status must load")[0].clone();
    stage_status(&repo, &file).expect("stage rename must work");

    let staged = load_status(&repo).expect("status must load")[0].clone();
    assert!(staged.staged && !staged.unstaged);
    unstage_status(&repo, &staged).expect("unstage rename must work");

    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, PathBuf::from("new.txt"));
    assert_eq!(files[0].old_path(), Some(Path::new("old.txt")));
    assert!(!files[0].staged);
    assert!(files[0].unstaged);
}

#[test]
fn discard_unstaged_rename_restores_old_file() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "old.txt", "one\ntwo\n");
    stage_file(&repo, Path::new("old.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("old.txt"), repo.join("new.txt")).expect("rename must work");
    let file = load_status(&repo).expect("status must load")[0].clone();
    discard_status(&repo, &file).expect("discard rename must work");

    assert!(load_status(&repo).expect("status must load").is_empty());
    assert!(!repo.join("new.txt").exists());
    assert_eq!(
        load_file_content(&repo, Path::new("old.txt")).expect("old file must load"),
        "one\ntwo\n"
    );
}

#[test]
fn discard_staged_rename_restores_old_index_and_file() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "old.txt", "one\ntwo\n");
    stage_file(&repo, Path::new("old.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("old.txt"), repo.join("new.txt")).expect("rename must work");
    let file = load_status(&repo).expect("status must load")[0].clone();
    stage_status(&repo, &file).expect("stage rename must work");
    let staged = load_status(&repo).expect("status must load")[0].clone();
    discard_status(&repo, &staged).expect("discard rename must work");

    assert!(load_status(&repo).expect("status must load").is_empty());
    assert!(!repo.join("new.txt").exists());
    assert_eq!(
        load_file_content(&repo, Path::new("old.txt")).expect("old file must load"),
        "one\ntwo\n"
    );
}

#[test]
fn staged_then_unstaged_rename_chain_keeps_head_origin() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "a.txt", "alpha\nbeta\n");
    stage_file(&repo, Path::new("a.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("a.txt"), repo.join("b.txt")).expect("rename must work");
    let file = load_status(&repo).expect("status must load")[0].clone();
    stage_status(&repo, &file).expect("stage rename must work");
    fs::rename(repo.join("b.txt"), repo.join("c.txt")).expect("second rename must work");

    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert_eq!(file.path, PathBuf::from("c.txt"));
    assert_eq!(file.old_path(), Some(Path::new("a.txt")));
    assert!(file.staged && file.unstaged);

    let index_change = file.index_change.as_ref().expect("staged side must exist");
    assert_eq!(index_change.old_path, PathBuf::from("a.txt"));
    assert_eq!(index_change.new_path, PathBuf::from("b.txt"));
    let workdir_change = file
        .workdir_change
        .as_ref()
        .expect("workdir side must exist");
    assert_eq!(workdir_change.old_path, PathBuf::from("b.txt"));
    assert_eq!(workdir_change.new_path, PathBuf::from("c.txt"));

    // Unstage rolls the index back to HEAD but leaves the workdir at C.
    unstage_status(&repo, file).expect("unstage chain must work");
    let files = load_status(&repo).expect("status must load");
    assert_eq!(files[0].path, PathBuf::from("c.txt"));
    assert_eq!(files[0].old_path(), Some(Path::new("a.txt")));
    assert!(!files[0].staged && files[0].unstaged);

    // Stage the chain again; the index records A -> C and commits as such.
    let file = files[0].clone();
    stage_status(&repo, &file).expect("stage chain must work");
    let staged = load_status(&repo).expect("status must load")[0].clone();
    assert!(staged.staged && !staged.unstaged);
    assert_eq!(staged.old_path(), Some(Path::new("a.txt")));
    create_commit(&repo, "rename chain", "").expect("commit must work");

    let history = load_history(&repo, 10).expect("history must load");
    let details = load_commit_details(&repo, &history[0].id).expect("details must load");
    assert_eq!(details.files.len(), 1);
    assert_eq!(details.files[0].path, PathBuf::from("c.txt"));
    assert_eq!(details.files[0].old_path, Some(PathBuf::from("a.txt")));
}

#[test]
fn discard_rename_chain_removes_all_new_paths() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "a.txt", "alpha\nbeta\n");
    stage_file(&repo, Path::new("a.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    fs::rename(repo.join("a.txt"), repo.join("b.txt")).expect("rename must work");
    let file = load_status(&repo).expect("status must load")[0].clone();
    stage_status(&repo, &file).expect("stage rename must work");
    fs::rename(repo.join("b.txt"), repo.join("c.txt")).expect("second rename must work");

    let file = load_status(&repo).expect("status must load")[0].clone();
    discard_status(&repo, &file).expect("discard chain must work");
    assert!(load_status(&repo).expect("status must load").is_empty());
    assert!(!repo.join("b.txt").exists());
    assert!(!repo.join("c.txt").exists());
    assert_eq!(
        load_file_content(&repo, Path::new("a.txt")).expect("old file must load"),
        "alpha\nbeta\n"
    );
}

#[test]
fn discard_all_on_fresh_repo_without_head_clears_everything() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "staged.txt", "one\n");
    stage_file(&repo, Path::new("staged.txt")).expect("stage must work");
    write_file(&repo, "untracked.txt", "two\n");

    discard_all_changes(&repo).expect("discard all must work without HEAD");
    assert!(load_status(&repo).expect("status must load").is_empty());
    assert!(!repo.join("staged.txt").exists());
    assert!(!repo.join("untracked.txt").exists());
}

#[test]
fn diff_matches_glob_characters_in_filename_literally() {
    let (_tmp, repo) = init_repo();
    write_file(&repo, "a[1].txt", "base\n");
    write_file(&repo, "a1.txt", "other\n");
    stage_file(&repo, Path::new("a[1].txt")).expect("stage must work");
    stage_file(&repo, Path::new("a1.txt")).expect("stage must work");
    create_commit(&repo, "add", "").expect("commit must work");

    write_file(&repo, "a[1].txt", "changed\n");
    let diff = load_diff(&repo, None, Path::new("a[1].txt")).expect("diff must load");
    assert!(
        diff.iter().any(|line| {
            matches!(line.kind, crate::git::DiffLineKind::Added) && line.content == "changed"
        }),
        "literal pathspec must show the bracket file change: {diff:?}"
    );
    assert!(
        !diff.iter().any(|line| line.content == "other"),
        "literal pathspec must not leak the a1.txt change: {diff:?}"
    );
}

fn set_identity(repo: &Path) {
    let repo = git2::Repository::open(repo).expect("repo must open");
    let mut cfg = repo.config().expect("config must load");
    cfg.set_str("user.name", "Test User")
        .expect("name must set");
    cfg.set_str("user.email", "test@example.com")
        .expect("email must set");
}

fn set_config(repo: &Path, key: &str, value: &str) {
    let repo = git2::Repository::open(repo).expect("repo must open");
    repo.config()
        .expect("config must load")
        .set_str(key, value)
        .expect("config must set");
}

fn head_oid(repo: &Path) -> String {
    let repo = git2::Repository::open(repo).expect("repo must open");
    repo.head()
        .expect("head must exist")
        .target()
        .expect("head must have target")
        .to_string()
}

fn default_branch(repo: &Path) -> String {
    // `Repository::head()` errors on an unborn branch; read the
    // symbolic ref target from `.git/HEAD` instead.
    let repo_handle = git2::Repository::open(repo).expect("repo must open");
    let head_text = fs::read_to_string(repo_handle.path().join("HEAD")).expect("HEAD must read");
    head_text
        .trim()
        .strip_prefix("ref: refs/heads/")
        .unwrap_or("main")
        .to_string()
}

fn switch_branch(repo: &Path, reference: &str) {
    let repo = git2::Repository::open(repo).expect("repo must open");
    repo.set_head(reference).expect("set head must work");
    let mut builder = git2::build::CheckoutBuilder::new();
    builder.force();
    repo.checkout_head(Some(&mut builder))
        .expect("checkout must work");
}

#[test]
fn staged_unstaged_and_combined_modes_are_independent() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(&repo, "f.txt", "a\nb\nc\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    create_commit(&repo, "base", "").expect("commit must work");

    write_file(&repo, "f.txt", "a\nB1\nc\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    write_file(&repo, "f.txt", "a\nB1\nc\nd\n");

    let staged = load_diff_with_mode(&repo, None, Path::new("f.txt"), DiffMode::Staged)
        .expect("staged diff must load");
    assert!(staged.iter().any(|l| l.content == "B1"), "{staged:?}");
    assert!(!staged.iter().any(|l| l.content == "d"), "{staged:?}");

    let unstaged = load_diff_with_mode(&repo, None, Path::new("f.txt"), DiffMode::Unstaged)
        .expect("unstaged diff must load");
    assert!(unstaged.iter().any(|l| l.content == "d"), "{unstaged:?}");
    // B1 is already indexed, so it can only appear as context here.
    assert!(
        !unstaged
            .iter()
            .any(|l| { l.content == "B1" && matches!(l.kind, crate::git::DiffLineKind::Added) }),
        "{unstaged:?}"
    );
    assert!(!unstaged.iter().any(|l| l.content == "b"), "{unstaged:?}");

    let combined = load_diff_with_mode(&repo, None, Path::new("f.txt"), DiffMode::Combined)
        .expect("combined diff must load");
    assert!(combined.iter().any(|l| l.content == "B1"), "{combined:?}");
    assert!(combined.iter().any(|l| l.content == "d"), "{combined:?}");
}

#[test]
fn partial_line_staging_stages_only_selected_lines() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(&repo, "f.txt", "one\ntwo\nthree\nfour\nfive\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    create_commit(&repo, "base", "").expect("commit must work");

    write_file(&repo, "f.txt", "one\nTWO\nthree\nFOUR\nfive\n");
    let staged = stage_selected_lines(&repo, Path::new("f.txt"), &LineSelection::new(&[2], &[2]))
        .expect("partial stage must work");
    assert_eq!(staged, 2);

    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert!(files[0].staged && files[0].unstaged, "{files:?}");

    let staged_diff = load_diff_with_mode(&repo, None, Path::new("f.txt"), DiffMode::Staged)
        .expect("staged diff must load");
    assert!(
        staged_diff.iter().any(|l| l.content == "TWO"),
        "{staged_diff:?}"
    );
    assert!(
        !staged_diff.iter().any(|l| l.content == "FOUR"),
        "{staged_diff:?}"
    );

    create_commit(&repo, "only line two", "").expect("commit must work");
    let content = fs::read_to_string(repo.join("f.txt")).expect("read must work");
    assert_eq!(content, "one\nTWO\nthree\nFOUR\nfive\n");
    // The FOUR change remains unstaged in the workdir.
    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert!(files[0].unstaged && !files[0].staged, "{files:?}");
}

#[test]
fn partial_staging_rejects_empty_and_unknown_selections() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(&repo, "f.txt", "one\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    create_commit(&repo, "base", "").expect("commit must work");
    write_file(&repo, "f.txt", "two\n");

    assert!(stage_selected_lines(&repo, Path::new("f.txt"), &LineSelection::default()).is_err());
    assert!(crate::git::stage_lines(&repo, Path::new("f.txt"), &[99], &[]).is_err());
}

#[cfg(unix)]
#[test]
fn non_utf8_path_roundtrips_status_diff_and_history() {
    use std::os::unix::ffi::OsStrExt;
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    let name = PathBuf::from(std::ffi::OsStr::from_bytes(b"bad-\xff.txt"));
    fs::write(repo.join(&name), "hello\n").expect("write must work");

    let files = load_status(&repo).expect("status must load");
    let entry = files
        .iter()
        .find(|f| f.path == name)
        .expect("non-UTF8 entry must appear in status");
    assert_eq!(entry.kind, FileChangeKind::Untracked);

    stage_status(&repo, entry).expect("stage must work");
    let oid = create_commit(&repo, "add non-utf8", "").expect("commit must work");
    assert!(load_status(&repo).expect("status must load").is_empty());

    let details = load_commit_details(&repo, &oid).expect("details must load");
    assert_eq!(details.files.len(), 1);
    assert_eq!(details.files[0].path, name);

    fs::write(repo.join(&name), "hello\nmore\n").expect("write must work");
    let diff = load_diff(&repo, None, &name).expect("diff must load");
    assert!(diff.iter().any(|l| l.content == "more"), "{diff:?}");
}

#[test]
fn repo_info_reports_unborn_branch_then_branch() {
    let (_tmp, repo) = init_repo();
    let info = load_repo_info(&repo).expect("info must load");
    assert!(matches!(info.head, HeadKind::Unborn(_)), "{info:?}");
    assert_eq!(info.state, RepoStateKind::Clean);

    set_identity(&repo);
    write_file(&repo, "f.txt", "one\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    create_commit(&repo, "base", "").expect("commit must work");

    let info = load_repo_info(&repo).expect("info must load");
    assert!(matches!(info.head, HeadKind::Branch(_)), "{info:?}");
}

#[test]
fn detached_head_info_and_create_branch_at_head() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(&repo, "f.txt", "one\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    let first = create_commit(&repo, "first", "").expect("commit must work");
    write_file(&repo, "f.txt", "two\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    create_commit(&repo, "second", "").expect("commit must work");

    crate::git::checkout_commit(&repo, &first).expect("checkout must work");
    let info = load_repo_info(&repo).expect("info must load");
    assert_eq!(info.head, HeadKind::Detached(first.clone()));

    create_branch_at_head(&repo, "rescue").expect("branch create must work");
    let info = load_repo_info(&repo).expect("info must load");
    assert_eq!(info.head, HeadKind::Branch("rescue".to_string()));
    assert_eq!(head_oid(&repo), first);
}

#[test]
fn soft_undo_keeps_changes_staged_and_restores_message() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(&repo, "f.txt", "one\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    let first = create_commit(&repo, "first", "").expect("commit must work");
    write_file(&repo, "f.txt", "two\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    create_commit(&repo, "second title", "second body").expect("commit must work");

    let info = soft_undo_last_commit(&repo).expect("soft undo must work");
    assert_eq!(info.title, "second title");
    assert_eq!(info.body, "second body");
    assert_eq!(head_oid(&repo), first);

    let files = load_status(&repo).expect("status must load");
    assert_eq!(files.len(), 1);
    assert!(files[0].staged && !files[0].unstaged, "{files:?}");
}

#[test]
fn soft_undo_refuses_root_commit() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(&repo, "f.txt", "one\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    create_commit(&repo, "only", "").expect("commit must work");
    assert!(soft_undo_last_commit(&repo).is_err());
}

#[test]
fn commit_pipeline_applies_cleanup_and_template_splits() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(
        &repo,
        "template.txt",
        "# guidance comment\nReal subject\n\nReal body\n# trailing comment\n",
    );
    set_config(&repo, "commit.template", "template.txt");
    let template = load_commit_template(&repo)
        .expect("template must load")
        .expect("template must exist");
    let (title, body) = split_title_body(&template);
    assert_eq!(title, "Real subject");
    assert_eq!(body, "Real body");

    write_file(&repo, "f.txt", "one\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    let mut opts = CommitOptions::new("  Spaced title  ", "Body\n# drop me\n\n\nMore");
    opts.run_hooks = false;
    let oid = create_commit_with_options(&repo, &opts).expect("commit must work");
    let repo_handle = git2::Repository::open(&repo).expect("repo must open");
    let commit = repo_handle
        .find_commit(oid.parse().expect("oid must parse"))
        .expect("commit must load");
    assert_eq!(
        commit.message().unwrap_or(""),
        "Spaced title\n\nBody\n\nMore\n"
    );
}

/// Build a repo mid-merge with a same-file conflict in the index:
/// HEAD (ours) edited `same.txt`, MERGE_HEAD (theirs) edited it too.
fn conflict_repo() -> (tempfile::TempDir, PathBuf, String) {
    let (tmp, repo) = init_repo();
    set_identity(&repo);
    let main_branch = default_branch(&repo);
    write_file(&repo, "same.txt", "base\n");
    stage_file(&repo, Path::new("same.txt")).expect("stage must work");
    create_commit(&repo, "base", "").expect("commit must work");

    {
        let repo_handle = git2::Repository::open(&repo).expect("repo must open");
        let head = repo_handle.head().expect("head must exist");
        let oid = head.target().expect("head target must exist");
        let commit = repo_handle.find_commit(oid).expect("commit must load");
        repo_handle
            .branch("feature", &commit, false)
            .expect("feature branch must be created");
    }
    switch_branch(&repo, "refs/heads/feature");
    write_file(&repo, "same.txt", "theirs\n");
    stage_file(&repo, Path::new("same.txt")).expect("stage must work");
    let feature_oid = create_commit(&repo, "feature change", "").expect("commit must work");

    switch_branch(&repo, &format!("refs/heads/{main_branch}"));
    write_file(&repo, "same.txt", "ours\n");
    stage_file(&repo, Path::new("same.txt")).expect("stage must work");
    create_commit(&repo, "main change", "").expect("commit must work");

    // Recreate the index stages a real merge would leave behind.
    {
        let repo_handle = git2::Repository::open(&repo).expect("repo must open");
        let base_oid = repo_handle.blob(b"base\n").expect("blob must write");
        let ours_oid = repo_handle.blob(b"ours\n").expect("blob must write");
        let theirs_oid = repo_handle.blob(b"theirs\n").expect("blob must write");
        let mut index = repo_handle.index().expect("index must load");
        let _ = index.remove_path(Path::new("same.txt"));
        for (stage, oid) in [(1u32, base_oid), (2, ours_oid), (3, theirs_oid)] {
            let entry = git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: oid,
                flags: (8u16) | ((stage as u16) << 12),
                flags_extended: 0,
                path: b"same.txt".to_vec(),
            };
            index.add(&entry).expect("conflict stage must add");
        }
        index.write().expect("index must write");
        repo_handle
            .reference(
                "MERGE_HEAD",
                feature_oid.parse().expect("oid must parse"),
                false,
                "merge",
            )
            .expect("MERGE_HEAD must be written");
        fs::write(
            repo_handle.path().join("MERGE_MSG"),
            "Merge branch 'feature'\n",
        )
        .expect("MERGE_MSG must write");
    }
    write_file(
        &repo,
        "same.txt",
        "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> feature\n",
    );
    (tmp, repo, feature_oid)
}

#[test]
fn merge_state_conflict_visibility_and_take_theirs_resolution() {
    let (_tmp, repo, feature_oid) = conflict_repo();

    let info = load_repo_info(&repo).expect("info must load");
    assert_eq!(info.state, RepoStateKind::Merge);
    assert_eq!(info.merge_head.as_deref(), Some(feature_oid.as_str()));
    assert_eq!(
        info.merge_message.as_deref(),
        Some("Merge branch 'feature'")
    );

    let files = load_status(&repo).expect("status must load");
    let entry = files
        .iter()
        .find(|f| f.path == Path::new("same.txt"))
        .expect("conflicted file must appear");
    assert!(entry.conflicted, "{entry:?}");
    assert_eq!(entry.kind, FileChangeKind::Conflicted);

    // Committing with conflicts is refused.
    let mut opts = CommitOptions::new("Merge branch 'feature'", "");
    opts.run_hooks = false;
    let err = create_commit_with_options(&repo, &opts).expect_err("conflicts must block commit");
    assert!(err.to_string().contains("unresolved conflicts"), "{err}");

    resolve_conflict(&repo, Path::new("same.txt"), ConflictSide::Theirs)
        .expect("resolution must work");
    let content = fs::read_to_string(repo.join("same.txt")).expect("read must work");
    assert_eq!(content, "theirs\n");

    let files = load_status(&repo).expect("status must load");
    assert!(files.iter().all(|f| !f.conflicted), "{files:?}");

    let merge_oid = create_commit_with_options(&repo, &opts).expect("merge commit must work");
    let repo_handle = git2::Repository::open(&repo).expect("repo must open");
    let merge = repo_handle
        .find_commit(merge_oid.parse().expect("oid must parse"))
        .expect("merge must load");
    assert_eq!(merge.parent_count(), 2, "merge commit needs two parents");
    assert_eq!(
        merge
            .parent(1)
            .expect("second parent must exist")
            .id()
            .to_string(),
        feature_oid
    );

    let info = load_repo_info(&repo).expect("info must load");
    assert_eq!(info.state, RepoStateKind::Clean);
    assert!(info.merge_head.is_none());
}

#[test]
fn abort_merge_restores_head_and_clears_state() {
    let (_tmp, repo, _feature_oid) = conflict_repo();
    abort_merge(&repo).expect("abort must work");

    let info = load_repo_info(&repo).expect("info must load");
    assert_eq!(info.state, RepoStateKind::Clean);
    assert!(info.merge_head.is_none());

    let content = fs::read_to_string(repo.join("same.txt")).expect("read must work");
    assert_eq!(content, "ours\n");
    assert!(load_status(&repo).expect("status must load").is_empty());
}

#[test]
fn clean_merge_completion_records_both_parents() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    let main_branch = default_branch(&repo);
    write_file(&repo, "base.txt", "base\n");
    stage_file(&repo, Path::new("base.txt")).expect("stage must work");
    let base = create_commit(&repo, "base", "").expect("commit must work");

    {
        let repo_handle = git2::Repository::open(&repo).expect("repo must open");
        let oid = base.parse().expect("oid must parse");
        let commit = repo_handle.find_commit(oid).expect("commit must load");
        repo_handle
            .branch("feature", &commit, false)
            .expect("feature branch must be created");
    }
    switch_branch(&repo, "refs/heads/feature");
    write_file(&repo, "feature.txt", "from feature\n");
    stage_file(&repo, Path::new("feature.txt")).expect("stage must work");
    let feature_oid = create_commit(&repo, "feature", "").expect("commit must work");

    switch_branch(&repo, &format!("refs/heads/{main_branch}"));
    write_file(&repo, "main.txt", "from main\n");
    stage_file(&repo, Path::new("main.txt")).expect("stage must work");
    create_commit(&repo, "main work", "").expect("commit must work");

    {
        let repo_handle = git2::Repository::open(&repo).expect("repo must open");
        let base_tree = repo_handle
            .find_commit(base.parse().expect("oid must parse"))
            .expect("base must load")
            .tree()
            .expect("base tree must load");
        let ours_tree = repo_handle
            .head()
            .expect("head must exist")
            .peel_to_tree()
            .expect("ours tree must load");
        let theirs_tree = repo_handle
            .find_commit(feature_oid.parse().expect("oid must parse"))
            .expect("feature must load")
            .tree()
            .expect("theirs tree must load");
        let mut merged = repo_handle
            .merge_trees(&base_tree, &ours_tree, &theirs_tree, None)
            .expect("merge must compute");
        assert!(!merged.has_conflicts());
        // Materialize the merged tree and refresh index stat data via
        // `add_path` (merged-index entries carry zeroed stat fields,
        // which would leave status permanently dirty).
        let merged_paths: Vec<PathBuf> = merged
            .iter()
            .map(|entry| crate::git::path_from_bytes(&entry.path))
            .collect();
        let tree_id = merged
            .write_tree_to(&repo_handle)
            .expect("merged tree must write");
        let tree = repo_handle
            .find_tree(tree_id)
            .expect("merged tree must load");
        let mut builder = git2::build::CheckoutBuilder::new();
        builder.force();
        repo_handle
            .checkout_tree(tree.as_object(), Some(&mut builder))
            .expect("merged checkout must work");
        let mut index = repo_handle.index().expect("index must load");
        index.clear().expect("index clear must work");
        for path in &merged_paths {
            index.add_path(path).expect("merged entry must add");
        }
        index.write().expect("index must write");
        repo_handle
            .reference(
                "MERGE_HEAD",
                feature_oid.parse().expect("oid must parse"),
                false,
                "merge",
            )
            .expect("MERGE_HEAD must be written");
        fs::write(
            repo_handle.path().join("MERGE_MSG"),
            "Merge branch 'feature'\n",
        )
        .expect("MERGE_MSG must write");
    }

    let mut opts = CommitOptions::new("Merge branch 'feature'", "");
    opts.run_hooks = false;
    let merge_oid = create_commit_with_options(&repo, &opts).expect("merge must complete");
    let repo_handle = git2::Repository::open(&repo).expect("repo must open");
    let merge = repo_handle
        .find_commit(merge_oid.parse().expect("oid must parse"))
        .expect("merge must load");
    assert_eq!(merge.parent_count(), 2);
    assert!(load_status(&repo).expect("status must load").is_empty());
}

#[cfg(unix)]
fn write_executable_hook(repo: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = repo.join(".git").join("hooks").join(name);
    fs::write(&hook, body).expect("hook write must work");
    let mut perms = fs::metadata(&hook)
        .expect("hook stat must work")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("hook chmod must work");
}

#[cfg(unix)]
#[test]
fn hooks_block_rewrite_and_observe_commit() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    write_file(&repo, "f.txt", "one\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");

    write_executable_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\necho blocked-by-pre-commit\nexit 1\n",
    );
    let err = create_commit(&repo, "title", "").expect_err("pre-commit must block");
    assert!(err.to_string().contains("blocked-by-pre-commit"), "{err}");
    assert!(
        load_history(&repo, 10)
            .expect("history must load")
            .is_empty()
    );

    write_executable_hook(&repo, "pre-commit", "#!/bin/sh\nexit 0\n");
    write_executable_hook(
        &repo,
        "prepare-commit-msg",
        "#!/bin/sh\nprintf 'rewritten title\\n' > \"$1\"\n",
    );
    let oid = create_commit(&repo, "original title", "").expect("commit must work");
    let repo_handle = git2::Repository::open(&repo).expect("repo must open");
    let commit = repo_handle
        .find_commit(oid.parse().expect("oid must parse"))
        .expect("commit must load");
    assert_eq!(
        commit.summary().expect("summary must load"),
        Some("rewritten title")
    );

    write_file(&repo, "f.txt", "two\n");
    stage_file(&repo, Path::new("f.txt")).expect("stage must work");
    write_executable_hook(
        &repo,
        "commit-msg",
        "#!/bin/sh\necho bad-message-rejected\nexit 1\n",
    );
    let err = create_commit(&repo, "another title", "").expect_err("commit-msg must block");
    assert!(err.to_string().contains("bad-message-rejected"), "{err}");
    fs::remove_file(repo.join(".git/hooks/commit-msg")).expect("hook removal must work");
    create_commit(&repo, "another title", "").expect("commit must work after hook removal");
}

#[test]
fn filtered_staging_cleans_blob_and_discard_smudges() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    set_config(&repo, "filter.upper.clean", "tr a-z A-Z");
    set_config(&repo, "filter.upper.smudge", "tr A-Z a-z");
    write_file(&repo, ".gitattributes", "*.up filter=upper\n");
    write_file(&repo, "data.up", "abc\n");
    stage_file(&repo, Path::new(".gitattributes")).expect("stage must work");
    stage_file(&repo, Path::new("data.up")).expect("stage must work");

    {
        let repo_handle = git2::Repository::open(&repo).expect("repo must open");
        let index = repo_handle.index().expect("index must load");
        let entry = index
            .get_path(Path::new("data.up"), 0)
            .expect("staged entry must exist");
        let blob = repo_handle.find_blob(entry.id).expect("blob must load");
        assert_eq!(blob.content(), b"ABC\n", "index must hold the cleaned blob");
    }

    create_commit(&repo, "add filtered", "").expect("commit must work");
    write_file(&repo, "data.up", "xyz\n");
    let entry = load_status(&repo)
        .expect("status must load")
        .into_iter()
        .find(|f| f.path == Path::new("data.up"))
        .expect("modified entry must exist");
    discard_status(&repo, &entry).expect("discard must work");
    let content = fs::read_to_string(repo.join("data.up")).expect("read must work");
    assert_eq!(content, "abc\n", "discard must smudge the restored blob");
}

#[cfg(unix)]
#[test]
fn lfs_driver_invokes_git_lfs_clean_and_smudge() {
    use std::os::unix::fs::PermissionsExt;
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    let bin = repo.join("fake-bin");
    fs::create_dir_all(&bin).expect("bin dir must be created");
    let log = repo.join("lfs.log");
    let script = bin.join("git-lfs");
    fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_LFS_LOG\"\nif [ \"$1\" = clean ]; then printf 'lfs-pointer\\n'; cat; else cat; fi\n",
    )
    .expect("fake git-lfs must write");
    let mut perms = fs::metadata(&script).expect("stat must work").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("chmod must work");

    // SAFETY: env mutation is process-global; this is the only test
    // invoking git-lfs, and no other test depends on these variables.
    let old_path = std::env::var_os("PATH");
    unsafe {
        std::env::set_var(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                old_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ),
        );
        std::env::set_var("FAKE_LFS_LOG", &log);
    }

    write_file(&repo, ".gitattributes", "*.bin filter=lfs\n");
    write_file(&repo, "data.bin", "payload\n");
    stage_file(&repo, Path::new(".gitattributes")).expect("stage must work");
    let stage_result = stage_file(&repo, Path::new("data.bin"));

    let blob_clean = {
        let repo_handle = git2::Repository::open(&repo).expect("repo must open");
        repo_handle
            .index()
            .expect("index must load")
            .get_path(Path::new("data.bin"), 0)
            .map(|entry| {
                repo_handle
                    .find_blob(entry.id)
                    .map(|blob| blob.content().to_vec())
            })
            .transpose()
    };

    let log_content = fs::read_to_string(&log).unwrap_or_default();
    unsafe {
        match old_path {
            Some(value) => std::env::set_var("PATH", value),
            None => std::env::remove_var("PATH"),
        }
        std::env::remove_var("FAKE_LFS_LOG");
    }

    stage_result.expect("filtered stage must work");
    assert_eq!(
        blob_clean.expect("blob lookup must work"),
        Some(b"lfs-pointer\npayload\n".to_vec())
    );
    assert!(
        log_content.contains("clean -- data.bin"),
        "git-lfs must be invoked for clean, log was: {log_content}"
    );
}

#[cfg(unix)]
fn insert_gitlink(repo: &Path, rel: &str, oid_hex: &str) {
    let repo_handle = git2::Repository::open(repo).expect("repo must open");
    let mut index = repo_handle.index().expect("index must load");
    let entry = git2::IndexEntry {
        ctime: git2::IndexTime::new(0, 0),
        mtime: git2::IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode: 0o160000,
        uid: 0,
        gid: 0,
        file_size: 0,
        id: oid_hex.parse().expect("oid must parse"),
        flags: rel.len() as u16,
        flags_extended: 0,
        path: rel.as_bytes().to_vec(),
    };
    index.add(&entry).expect("gitlink must add");
    index.write().expect("index must write");
}

#[cfg(unix)]
#[test]
fn submodule_pointer_status_diff_and_stage() {
    let (_tmp, repo) = init_repo();
    set_identity(&repo);
    let nested_path = repo.join("sub");
    git2::Repository::init(&nested_path).expect("nested repo must init");
    set_identity(&nested_path);
    write_file(&nested_path, "file.txt", "one\n");
    stage_file(&nested_path, Path::new("file.txt")).expect("nested stage must work");
    let sub_one = create_commit(&nested_path, "sub one", "").expect("nested commit must work");

    write_file(
        &repo,
        ".gitmodules",
        "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
    );
    insert_gitlink(&repo, "sub", &sub_one);
    stage_file(&repo, Path::new(".gitmodules")).expect("stage must work");
    create_commit(&repo, "add submodule", "").expect("parent commit must work");

    write_file(&nested_path, "file.txt", "two\n");
    stage_file(&nested_path, Path::new("file.txt")).expect("nested stage must work");
    let sub_two = create_commit(&nested_path, "sub two", "").expect("nested commit must work");

    let files = load_status(&repo).expect("status must load");
    let entry = files
        .iter()
        .find(|f| f.path == Path::new("sub"))
        .expect("submodule entry must appear");
    assert_eq!(entry.kind, FileChangeKind::Submodule, "{entry:?}");
    assert_eq!(entry.submodule_recorded.as_deref(), Some(sub_one.as_str()));
    assert_eq!(entry.submodule_current.as_deref(), Some(sub_two.as_str()));

    let diff = load_diff_with_mode(&repo, None, Path::new("sub"), DiffMode::Combined)
        .expect("submodule diff must load");
    assert!(
        diff.iter().any(|l| l.content.contains("Checked out")),
        "{diff:?}"
    );

    stage_status(&repo, entry).expect("pointer stage must work");
    let files = load_status(&repo).expect("status must load");
    let entry = files
        .iter()
        .find(|f| f.path == Path::new("sub"))
        .expect("staged submodule entry must remain");
    assert!(entry.staged, "{entry:?}");

    create_commit(&repo, "bump submodule", "").expect("parent commit must work");
    let files = load_status(&repo).expect("status must load");
    assert!(
        files.iter().all(|f| f.path != Path::new("sub")),
        "{files:?}"
    );
}
