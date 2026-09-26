//! Diff loading with streaming (`Diff::foreach`) and strict bounds.
//!
//! Diffs are never loaded as one big string: `libgit2` streams chunks through
//! the `foreach` callbacks and we keep at most [`MAX_DIFF_LINES`] parsed lines
//! per file. Context is limited to 3 lines to keep rendering cheap.

use anyhow::{Context, Result};
use git2::{DiffOptions, Repository};
use std::path::Path;

/// Hard cap of diff lines kept per file for UI rendering.
pub const MAX_DIFF_LINES: usize = 2000;
/// Maximum workdir file size (bytes) loaded into the editor.
pub const MAX_FILE_BYTES: u64 = 512 * 1024;
/// Maximum characters kept per diff line (long lines are truncated).
const MAX_LINE_CHARS: usize = 500;
/// Context size used for full-file diffs so per-hunk gaps can expand.
///
/// The UI collapses long unchanged runs client-side; loading with a very
/// large context guarantees no hidden lines are lost server-side. The result
/// is still bounded by [`MAX_DIFF_LINES`].
pub const FULL_DIFF_CONTEXT: u32 = 100_000;

/// Kind of a single diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Added,
    Removed,
    Context,
    HunkHeader,
    Binary,
}

/// One parsed diff line with optional old/new line numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_lineno: Option<u32>,
    pub new_lineno: Option<u32>,
    pub content: String,
}

/// Load the diff for one repository-relative path.
///
/// Loads with full context so the UI can collapse long unchanged runs into
/// per-hunk expandable gaps. The result stays bounded by [`MAX_DIFF_LINES`].
/// Shows staged + unstaged changes against HEAD (when HEAD exists), so the
/// tab always reflects what committing would record. Untracked files are
/// rendered as all-added lines streamed from disk.
pub fn load_diff(repo_path: &Path, rel_path: &Path) -> Result<Vec<DiffLine>> {
    load_diff_with_context(repo_path, rel_path, FULL_DIFF_CONTEXT)
}

/// Same as [`load_diff`] with an explicit context size (used by tests).
pub fn load_diff_with_context(
    repo_path: &Path,
    rel_path: &Path,
    context_lines: u32,
) -> Result<Vec<DiffLine>> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let path_str = match rel_path.to_str() {
        Some(s) => s.to_string(),
        None => {
            return Err(anyhow::anyhow!(
                "cannot diff non-UTF8 path: {}",
                rel_path.display()
            ));
        }
    };

    let mut opts = DiffOptions::new();
    opts.context_lines(context_lines)
        .interhunk_lines(context_lines)
        .minimal(true)
        .pathspec(path_str.as_str())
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

    let (mut lines, matched_file) = diff_lines_from(&diff)?;

    if !matched_file || lines.is_empty() {
        // Likely an untracked file: stream its content as added lines.
        if let Ok(content) = load_file_content(repo_path, rel_path)
            && !content.is_empty()
        {
            lines = content
                .lines()
                .take(MAX_DIFF_LINES)
                .enumerate()
                .map(|(i, l)| DiffLine {
                    kind: DiffLineKind::Added,
                    old_lineno: None,
                    new_lineno: Some((i as u32).saturating_add(1)),
                    content: truncate(l, MAX_LINE_CHARS),
                })
                .collect();
        }
    }

    if lines.len() == MAX_DIFF_LINES {
        lines.push(DiffLine {
            kind: DiffLineKind::HunkHeader,
            old_lineno: None,
            new_lineno: None,
            content: format!("… diff truncated at {MAX_DIFF_LINES} lines …"),
        });
    }

    Ok(lines)
}

/// Stream a computed `git2::Diff` into bounded [`DiffLine`]s.
///
/// Returns the parsed lines plus whether the diff matched at least one file.
/// Shared by workdir diffs and historic commit diffs so both stay under
/// [`MAX_DIFF_LINES`] with identical truncation rules.
pub fn diff_lines_from(diff: &git2::Diff) -> Result<(Vec<DiffLine>, bool)> {
    let lines = std::cell::RefCell::new(Vec::<DiffLine>::new());
    let old_counter = std::cell::Cell::new(0u32);
    let new_counter = std::cell::Cell::new(0u32);
    let matched_file = std::cell::Cell::new(false);

    let push_line = |line: DiffLine| {
        if lines.borrow().len() < MAX_DIFF_LINES {
            lines.borrow_mut().push(line);
            true
        } else {
            false
        }
    };

    let foreach_result = diff.foreach(
        &mut |_file, _progress| {
            matched_file.set(true);
            true
        },
        None,
        Some(&mut |_file, hunk| {
            old_counter.set(hunk.old_start());
            new_counter.set(hunk.new_start());
            let header_suffix = truncate(&String::from_utf8_lossy(hunk.header()), MAX_LINE_CHARS);
            let header = format!(
                "@@ -{},{} +{},{} @@{}",
                hunk.old_start(),
                hunk.old_lines(),
                hunk.new_start(),
                hunk.new_lines(),
                header_suffix,
            );
            push_line(DiffLine {
                kind: DiffLineKind::HunkHeader,
                old_lineno: None,
                new_lineno: None,
                content: header,
            });
            true
        }),
        Some(&mut |_file, _hunk, line| {
            if lines.borrow().len() >= MAX_DIFF_LINES {
                return false;
            }
            let origin = line.origin();
            let text = truncate(&String::from_utf8_lossy(line.content()), MAX_LINE_CHARS);
            match origin {
                '+' => {
                    let current = new_counter.get();
                    push_line(DiffLine {
                        kind: DiffLineKind::Added,
                        old_lineno: None,
                        new_lineno: Some(current),
                        content: text,
                    });
                    new_counter.set(current.saturating_add(1));
                }
                '-' => {
                    let current = old_counter.get();
                    push_line(DiffLine {
                        kind: DiffLineKind::Removed,
                        old_lineno: Some(current),
                        new_lineno: None,
                        content: text,
                    });
                    old_counter.set(current.saturating_add(1));
                }
                ' ' => {
                    let old = old_counter.get();
                    let new = new_counter.get();
                    push_line(DiffLine {
                        kind: DiffLineKind::Context,
                        old_lineno: Some(old),
                        new_lineno: Some(new),
                        content: text,
                    });
                    old_counter.set(old.saturating_add(1));
                    new_counter.set(new.saturating_add(1));
                }
                'H' | 'F' => {
                    push_line(DiffLine {
                        kind: DiffLineKind::HunkHeader,
                        old_lineno: None,
                        new_lineno: None,
                        content: text,
                    });
                }
                'B' => {
                    push_line(DiffLine {
                        kind: DiffLineKind::Binary,
                        old_lineno: None,
                        new_lineno: None,
                        content: text,
                    });
                }
                _ => {}
            }
            true
        }),
    );

    if let Err(err) = foreach_result {
        return Err(anyhow::anyhow!("failed to stream diff: {}", err.message()));
    }

    let mut lines = lines.into_inner();
    if lines.len() == MAX_DIFF_LINES {
        lines.push(DiffLine {
            kind: DiffLineKind::HunkHeader,
            old_lineno: None,
            new_lineno: None,
            content: format!("… diff truncated at {MAX_DIFF_LINES} lines …"),
        });
    }

    Ok((lines, matched_file.get()))
}

/// Load the current workdir content of a file for in-app editing.
///
/// Files larger than [`MAX_FILE_BYTES`] are rejected to avoid memory spikes.
pub fn load_file_content(repo_path: &Path, rel_path: &Path) -> Result<String> {
    let absolute = repo_path.join(rel_path);
    let metadata = std::fs::metadata(&absolute)
        .with_context(|| format!("cannot read {}", rel_path.display()))?;
    if !metadata.is_file() {
        return Ok(String::new());
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(anyhow::anyhow!(
            "file {} is larger than {} KB, refusing to load into editor",
            rel_path.display(),
            MAX_FILE_BYTES / 1024
        ));
    }
    let bytes =
        std::fs::read(&absolute).with_context(|| format!("cannot read {}", rel_path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Persist edited content back to the workdir file.
pub fn save_file_content(repo_path: &Path, rel_path: &Path, content: &str) -> Result<()> {
    let absolute = repo_path.join(rel_path);
    if let Some(parent) = absolute.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    std::fs::write(&absolute, content)
        .with_context(|| format!("cannot write {}", rel_path.display()))?;
    Ok(())
}

fn truncate(text: &str, max_chars: usize) -> String {
    let clean = text.strip_suffix('\n').unwrap_or(text);
    let clean = clean.strip_suffix('\r').unwrap_or(clean);
    if clean.chars().count() > max_chars {
        let truncated: String = clean.chars().take(max_chars).collect();
        format!("{truncated}…")
    } else {
        clean.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{load_diff_with_context, truncate};

    #[test]
    fn truncate_keeps_short_lines() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_strips_newline_and_limits() {
        assert_eq!(truncate("abcdef\n", 3), "abc…");
    }

    #[test]
    fn full_context_contains_more_lines_than_minimal() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path();
        git2::Repository::init(repo_path).expect("test repo must init");
        let body: String = (1..=40).map(|n| format!("line {n}\n")).collect();
        std::fs::write(repo_path.join("big.txt"), &body).expect("write must work");
        crate::git::stage_file(repo_path, std::path::Path::new("big.txt"))
            .expect("stage must work");
        crate::git::create_commit(repo_path, "add big", "").expect("commit must work");

        let edited: String = (1..=40)
            .map(|n| {
                if n == 20 {
                    "changed line\n".to_string()
                } else {
                    format!("line {n}\n")
                }
            })
            .collect();
        std::fs::write(repo_path.join("big.txt"), &edited).expect("write must work");

        let minimal = load_diff_with_context(repo_path, std::path::Path::new("big.txt"), 1)
            .expect("diff must load");
        let full = load_diff_with_context(repo_path, std::path::Path::new("big.txt"), 100_000)
            .expect("diff must load");
        let minimal_context = minimal
            .iter()
            .filter(|l| matches!(l.kind, crate::git::DiffLineKind::Context))
            .count();
        let full_context = full
            .iter()
            .filter(|l| matches!(l.kind, crate::git::DiffLineKind::Context))
            .count();
        assert!(full_context > minimal_context);
        assert!(full_context >= 39);
    }
}
