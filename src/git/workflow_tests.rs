//! End-to-end workflow tests against a temporary real repository.
//!
//! These tests drive the public `git` layer (status → stage → diff →
//! commit → discard) using `git2` itself to create the fixture repo, so no
//! system `git` binary is involved.

use crate::git::diff::load_file_content;
use crate::git::repository::{discard_file, discard_status};
use crate::git::stage::{stage_file, stage_status, unstage_file, unstage_status};
use crate::git::{
    FileChangeKind, create_commit, discard_all_changes, load_commit_details, load_diff,
    load_history, load_status, save_file_content,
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
