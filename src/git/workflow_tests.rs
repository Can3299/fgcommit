//! End-to-end workflow tests against a temporary real repository.
//!
//! These tests drive the public `git` layer (status → stage → diff →
//! commit → discard) using `git2` itself to create the fixture repo, so no
//! system `git` binary is involved.

use crate::git::diff::load_file_content;
use crate::git::{
    FileChangeKind, create_commit, discard_all_changes, discard_file, load_diff, load_status,
    save_file_content, stage_file, unstage_file,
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

    let diff = load_diff(&repo, Path::new("notes.txt")).expect("diff must load");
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
    let diff = load_diff(&repo, Path::new("code.txt")).expect("diff must load");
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
