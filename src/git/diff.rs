//! Diff loading with streaming (`Diff::foreach`) and strict bounds.
//!
//! Diffs are never loaded as one big string: `libgit2` streams chunks through
//! the `foreach` callbacks and we keep at most [`MAX_DIFF_LINES`] parsed lines
//! per file. Context is limited to 3 lines to keep rendering cheap.

use anyhow::{Context, Result};
use git2::{Delta, DiffFindOptions, DiffOptions, Repository};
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

/// Which sides of the working copy a diff spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffMode {
    /// HEAD → workdir with index applied (staged + unstaged combined).
    #[default]
    Combined,
    /// HEAD → index: exactly what committing would record.
    Staged,
    /// Index → workdir: not yet staged changes.
    Unstaged,
}

/// Load the diff for one repository-relative path.
///
/// `old_path` is the rename origin from [`crate::git::FileStatus::old_path`]
/// (`None` for non-renames). Both endpoints are loaded so libgit2 can pair a
/// rename instead of showing only the old file as deleted.
///
/// Loads with full context so the UI can collapse long unchanged runs into
/// per-hunk expandable gaps. The result stays bounded by [`MAX_DIFF_LINES`].
/// Shows staged + unstaged changes against HEAD (when HEAD exists), so the
/// tab always reflects what committing would record. Untracked files are
/// rendered as all-added lines streamed from disk.
pub fn load_diff(
    repo_path: &Path,
    old_path: Option<&Path>,
    rel_path: &Path,
) -> Result<Vec<DiffLine>> {
    load_diff_with_mode(repo_path, old_path, rel_path, DiffMode::Combined)
}

/// Load the diff for one path restricted to one [`DiffMode`].
pub fn load_diff_with_mode(
    repo_path: &Path,
    old_path: Option<&Path>,
    rel_path: &Path,
    mode: DiffMode,
) -> Result<Vec<DiffLine>> {
    load_diff_inner(repo_path, old_path, rel_path, FULL_DIFF_CONTEXT, mode)
}

/// Same as [`load_diff`] with an explicit context size (used by tests).
pub fn load_diff_with_context(
    repo_path: &Path,
    old_path: Option<&Path>,
    rel_path: &Path,
    context_lines: u32,
) -> Result<Vec<DiffLine>> {
    load_diff_inner(
        repo_path,
        old_path,
        rel_path,
        context_lines,
        DiffMode::Combined,
    )
}

fn load_diff_inner(
    repo_path: &Path,
    old_path: Option<&Path>,
    rel_path: &Path,
    context_lines: u32,
    mode: DiffMode,
) -> Result<Vec<DiffLine>> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    // Submodules have no line diff in the parent repo: show the pointer
    // change (and nested dirty state) instead of an empty pane.
    if let Some(lines) = submodule_diff_lines(&repo, rel_path) {
        return Ok(lines);
    }

    let is_rename = old_path.is_some_and(|old| old != rel_path);

    let mut opts = DiffOptions::new();
    opts.context_lines(context_lines)
        .interhunk_lines(context_lines)
        .minimal(true)
        // Pathspecs are repository paths from the status list, not patterns:
        // a file named e.g. `a[1].txt` must match literally, not as fnmatch.
        .disable_pathspec_match(true)
        .pathspec(rel_path)
        // Untracked-content inclusion is only needed to pair renames in
        // the combined view; other modes render untracked files from
        // disk (unstaged) or not at all (staged).
        .include_untracked(is_rename && mode == DiffMode::Combined)
        .recurse_untracked_dirs(is_rename && mode == DiffMode::Combined)
        .show_untracked_content(is_rename && mode == DiffMode::Combined);
    if let Some(old_path) = old_path
        && old_path != rel_path
    {
        opts.pathspec(old_path);
    }

    let head_tree = repo
        .head()
        .ok()
        .and_then(|h| h.target())
        .and_then(|oid| repo.find_commit(oid).ok())
        .and_then(|c| c.tree().ok());

    let mut diff = match mode {
        DiffMode::Combined => repo
            .diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut opts))
            .context("failed to compute diff")?,
        DiffMode::Staged => {
            let index = repo.index().context("failed to read git index")?;
            repo.diff_tree_to_index(head_tree.as_ref(), Some(&index), Some(&mut opts))
                .context("failed to compute staged diff")?
        }
        DiffMode::Unstaged => {
            let index = repo.index().context("failed to read git index")?;
            repo.diff_index_to_workdir(Some(&index), Some(&mut opts))
                .context("failed to compute unstaged diff")?
        }
    };

    if is_rename {
        let mut find_opts = DiffFindOptions::new();
        find_opts.renames(true).for_untracked(true);
        diff.find_similar(Some(&mut find_opts))
            .context("failed to detect renames in diff")?;
    }

    // A rename with identical content produces no hunks. Render the content as
    // context (not added lines) so the tab shows the truth and the inline model
    // still covers the whole file.
    let renamed_target = is_rename
        && diff.deltas().any(|delta| {
            delta.status() == Delta::Renamed && delta.new_file().path() == Some(rel_path)
        });

    let (mut lines, matched_file) = diff_lines_from(&diff)?;

    if renamed_target && lines.is_empty() {
        // Identical-content rename: show the staged content in Staged
        // mode (the workdir file may carry further unstaged edits), the
        // workdir content otherwise.
        let content = match mode {
            DiffMode::Staged => load_index_content(&repo, rel_path),
            _ => load_file_content(repo_path, rel_path).ok(),
        };
        if let Some(content) = content
            && !content.is_empty()
            && !content.contains('\0')
        {
            lines = content
                .lines()
                .take(MAX_DIFF_LINES)
                .enumerate()
                .map(|(i, l)| {
                    let lineno = (i as u32).saturating_add(1);
                    DiffLine {
                        kind: DiffLineKind::Context,
                        old_lineno: Some(lineno),
                        new_lineno: Some(lineno),
                        content: truncate(l, MAX_LINE_CHARS),
                    }
                })
                .collect();
        }
    } else if mode != DiffMode::Staged && (!matched_file || lines.is_empty()) {
        // Likely an untracked file: stream its content as added lines.
        // (In Staged mode an untracked file legitimately has no staged
        // diff, so the fallback must not invent one.)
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

/// Content of the index blob at `rel_path`, capped like the editor
/// load. Used for staged-mode rendering of identical-content renames.
fn load_index_content(repo: &Repository, rel_path: &Path) -> Option<String> {
    let index = repo.index().ok()?;
    let entry = index.get_path(rel_path, 0)?;
    let blob = repo.find_blob(entry.id).ok()?;
    if blob.size() > MAX_FILE_BYTES as usize {
        return None;
    }
    Some(String::from_utf8_lossy(blob.content()).into_owned())
}

fn short_oid(oid: &str) -> String {
    oid.chars().take(12).collect()
}

/// Synthetic diff lines for a submodule gitlink: the recorded pointer,
/// the checked-out pointer, and nested dirty state. Returns `None`
/// when `rel_path` is not a submodule gitlink.
fn submodule_diff_lines(repo: &Repository, rel_path: &Path) -> Option<Vec<DiffLine>> {
    // `find_submodule` keys by .gitmodules name, not path; match by path.
    let submodule = repo
        .submodules()
        .ok()
        .and_then(|submodules| submodules.into_iter().find(|sub| sub.path() == rel_path));
    let index = repo.index().ok();
    let gitlink_entry = index.as_ref().and_then(|index| {
        (0..=3)
            .find_map(|stage| index.get_path(rel_path, stage))
            .filter(|entry| entry.mode == 0o160000)
    });
    if submodule.is_none() && gitlink_entry.is_none() {
        return None;
    }
    let recorded = submodule
        .as_ref()
        .and_then(|sub| sub.head_id())
        .or_else(|| gitlink_entry.as_ref().map(|entry| entry.id));
    let current = submodule.as_ref().and_then(|sub| sub.workdir_id());
    let mut lines = vec![DiffLine {
        kind: DiffLineKind::HunkHeader,
        old_lineno: None,
        new_lineno: None,
        content: format!("Submodule {}", rel_path.display()),
    }];
    let push_context = |lines: &mut Vec<DiffLine>, content: String| {
        lines.push(DiffLine {
            kind: DiffLineKind::Context,
            old_lineno: None,
            new_lineno: None,
            content,
        });
    };
    match (recorded, current) {
        (Some(recorded), Some(current)) => {
            push_context(
                &mut lines,
                format!("Recorded:  {}", short_oid(&recorded.to_string())),
            );
            push_context(
                &mut lines,
                format!("Checked out: {}", short_oid(&current.to_string())),
            );
            if recorded != current {
                push_context(
                    &mut lines,
                    "Pointer has moved; stage the submodule to record the new commit.".to_string(),
                );
            }
        }
        (Some(recorded), None) => {
            push_context(
                &mut lines,
                format!("Recorded:  {}", short_oid(&recorded.to_string())),
            );
            push_context(
                &mut lines,
                "Submodule is not initialized in the worktree.".to_string(),
            );
        }
        (None, Some(current)) => {
            push_context(
                &mut lines,
                format!("Checked out: {}", short_oid(&current.to_string())),
            );
        }
        (None, None) => {
            push_context(
                &mut lines,
                "Submodule has no recorded commit yet.".to_string(),
            );
        }
    }
    if let Some(sub) = &submodule
        && let Ok(nested) = sub.open()
    {
        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true).include_ignored(false);
        if let Ok(statuses) = nested.statuses(Some(&mut opts))
            && !statuses.is_empty()
        {
            push_context(
                &mut lines,
                format!(
                    "Submodule worktree has {} uncommitted change(s).",
                    statuses.len()
                ),
            );
        }
    }
    Some(lines)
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
        // Returning `false` from a `foreach` callback aborts iteration with
        // `GIT_EUSER`. The only abort path above is hitting `MAX_DIFF_LINES`,
        // so treat that code as expected truncation instead of a failure.
        // `libgit2` sets no message for user aborts, which previously surfaced
        // as the confusing "failed to stream diff: no error".
        let is_truncation_abort =
            err.code() == git2::ErrorCode::User && lines.borrow().len() >= MAX_DIFF_LINES;
        if !is_truncation_abort {
            return Err(anyhow::anyhow!("failed to stream diff: {}", err.message()));
        }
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
    let absolute = crate::git::resolve_inside_repo(repo_path, rel_path)?;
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

/// Load workdir content strictly for the inline editor.
///
/// Unlike [`load_file_content`] (which is lossy so diffs can still render),
/// this rejects non-UTF8 files: saving a lossy round-trip would permanently
/// corrupt binary content, so such files stay read-only in the UI.
pub fn load_text_content(repo_path: &Path, rel_path: &Path) -> Result<String> {
    let absolute = crate::git::resolve_inside_repo(repo_path, rel_path)?;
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
    String::from_utf8(bytes).with_context(|| {
        format!(
            "file {} is not valid UTF-8, opened read-only",
            rel_path.display()
        )
    })
}

/// Split loaded content into lines without endings, preserving the trailing
/// newline flag so saving round-trips byte-identically when unedited.
///
/// Splits on `'\n'` only (never `str::lines`, which strips `\r` and would
/// silently convert CRLF files to LF on save).
pub fn split_content_lines(content: &str) -> (Vec<String>, bool) {
    if content.is_empty() {
        return (Vec::new(), true);
    }
    let final_newline = content.ends_with('\n');
    let mut parts: Vec<String> = content.split('\n').map(str::to_string).collect();
    if final_newline {
        // A trailing newline leaves a final empty segment; drop it so it is
        // represented by `final_newline` instead of a phantom empty line.
        parts.pop();
    }
    (parts, final_newline)
}

/// Whether the diff was cut off at [`MAX_DIFF_LINES`].
///
/// Inline editing is disabled for truncated diffs: the model would not cover
/// the whole file and saving could drop unseen lines.
pub fn is_truncated_diff(lines: &[DiffLine]) -> bool {
    // Only the synthetic footer is a hunk header with this text; matching on
    // content alone would misclassify file content that happens to contain
    // the same phrase.
    lines
        .iter()
        .any(|l| l.kind == DiffLineKind::HunkHeader && l.content.contains("diff truncated at"))
}

/// Whether the diff contains binary content (not line-editable).
pub fn is_binary_diff(lines: &[DiffLine]) -> bool {
    lines.iter().any(|l| l.kind == DiffLineKind::Binary)
}

/// Whether every base-file line is represented by the diff.
///
/// With full-context diffs every workdir line appears as an added or context
/// line; only then is it safe to rebuild the file from the inline model.
pub fn diff_covers_base(lines: &[DiffLine], base_len: usize) -> bool {
    let covered = lines
        .iter()
        .filter(|l| matches!(l.kind, DiffLineKind::Added | DiffLineKind::Context))
        .count();
    covered == base_len
}

/// Diff-derived anchors for the inline editor, keyed by base-file position.
///
/// Position `base_len` means "after the last line" (used for trailing
/// removed blocks, hunk footers and appended insertions).
#[derive(Debug, Default)]
pub struct InlineModel {
    /// Base indexes holding added (new) lines; the rest is context.
    pub added_lines: std::collections::HashSet<usize>,
    /// Old (HEAD-side) line number per base line.
    pub old_linenos: Vec<Option<u32>>,
    /// Read-only removed lines shown before a base position.
    pub removed_before: std::collections::HashMap<usize, Vec<DiffLine>>,
    /// Hunk headers shown before a base position.
    pub hunks_before: std::collections::HashMap<usize, Vec<DiffLine>>,
}

/// Build inline-editor anchors from a loaded diff.
///
/// Added/context lines map to base positions through their new line numbers;
/// removed lines and hunk headers anchor before the next base line (or the
/// end of file when nothing follows them).
pub fn build_inline_model(diff_lines: &[DiffLine], base_len: usize) -> InlineModel {
    use std::collections::{HashMap, HashSet};
    let mut model = InlineModel {
        added_lines: HashSet::new(),
        old_linenos: vec![None; base_len],
        removed_before: HashMap::new(),
        hunks_before: HashMap::new(),
    };
    let mut pending_removed: Vec<DiffLine> = Vec::new();
    let mut pending_hunks: Vec<DiffLine> = Vec::new();
    let mut fallback_idx = 0usize;
    // Positions already claimed through explicit new line numbers. The
    // fallback path consults this set instead of `old_linenos`, because
    // added lines legitimately leave `old_linenos` as `None` and would
    // otherwise look unclaimed.
    let mut claimed: HashSet<usize> = HashSet::new();

    for line in diff_lines {
        match line.kind {
            DiffLineKind::Added | DiffLineKind::Context => {
                let mut base_idx = line.new_lineno.and_then(|n| {
                    if n >= 1 {
                        usize::try_from(n.saturating_sub(1)).ok()
                    } else {
                        None
                    }
                });
                if base_idx.is_none() {
                    // Defensive fallback for diffs without new line numbers:
                    // assign the next unclaimed base position in order.
                    while fallback_idx < base_len && claimed.contains(&fallback_idx) {
                        fallback_idx += 1;
                    }
                    if fallback_idx < base_len {
                        base_idx = Some(fallback_idx);
                        fallback_idx += 1;
                    }
                }
                if let Some(idx) = base_idx
                    && idx < base_len
                {
                    claimed.insert(idx);
                    if line.kind == DiffLineKind::Added {
                        model.added_lines.insert(idx);
                    }
                    if let Some(slot) = model.old_linenos.get_mut(idx) {
                        *slot = line.old_lineno;
                    }
                    if !pending_hunks.is_empty() {
                        model
                            .hunks_before
                            .entry(idx)
                            .or_default()
                            .append(&mut pending_hunks);
                    }
                    if !pending_removed.is_empty() {
                        model
                            .removed_before
                            .entry(idx)
                            .or_default()
                            .append(&mut pending_removed);
                    }
                }
            }
            DiffLineKind::Removed => pending_removed.push(line.clone()),
            DiffLineKind::HunkHeader => {
                if line.content.contains("diff truncated at") {
                    continue;
                }
                pending_hunks.push(line.clone());
            }
            DiffLineKind::Binary => {}
        }
    }
    if !pending_hunks.is_empty() {
        model
            .hunks_before
            .entry(base_len)
            .or_default()
            .append(&mut pending_hunks);
    }
    if !pending_removed.is_empty() {
        model
            .removed_before
            .entry(base_len)
            .or_default()
            .append(&mut pending_removed);
    }
    model
}

/// Strip a single trailing carriage return for display and comparison.
///
/// Row editors show lines without `\r` so CRLF files edit like LF ones;
/// the save path restores the original ending per line.
pub fn strip_trailing_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// Render the file content to persist from the inline editing model.
///
/// `inserted_before` maps a base position to lines inserted before it; the
/// key `base_lines.len()` means appended after the last line. Deleted base
/// lines are omitted, overrides replace base content. Joining with `'\n'`
/// plus the preserved `final_newline` keeps the trailing newline intact, and
/// CRLF endings are restored per line (edited rows inherit the replaced
/// base line's ending, inserted rows inherit the file's dominant ending),
/// so an unedited model round-trips byte-identically.
pub fn render_inline_save(
    base_lines: &[String],
    overrides: &std::collections::HashMap<usize, String>,
    deleted: &std::collections::HashSet<usize>,
    inserted_before: &std::collections::HashMap<usize, Vec<String>>,
    final_newline: bool,
) -> String {
    fn restore_ending(text: &str, crlf: bool) -> String {
        if crlf && !text.ends_with('\r') {
            format!("{text}\r")
        } else {
            text.to_string()
        }
    }
    let file_crlf = base_lines.iter().any(|line| line.ends_with('\r'));
    let mut out: Vec<String> = Vec::new();
    for (idx, base) in base_lines.iter().enumerate() {
        if let Some(extra) = inserted_before.get(&idx) {
            out.extend(extra.iter().map(|line| restore_ending(line, file_crlf)));
        }
        if deleted.contains(&idx) {
            continue;
        }
        if let Some(edited) = overrides.get(&idx) {
            out.push(restore_ending(edited, base.ends_with('\r')));
        } else {
            out.push(base.clone());
        }
    }
    if let Some(extra) = inserted_before.get(&base_lines.len()) {
        out.extend(extra.iter().map(|line| restore_ending(line, file_crlf)));
    }
    let mut content = out.join("\n");
    if final_newline && !out.is_empty() {
        content.push('\n');
    }
    content
}

/// Persist edited content back to the workdir file.
pub fn save_file_content(repo_path: &Path, rel_path: &Path, content: &str) -> Result<()> {
    // Creates parent directories only after proving the deepest
    // existing ancestor stays inside the repository.
    let absolute = crate::git::resolve_inside_repo_for_save(repo_path, rel_path)?;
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
    use super::{
        MAX_DIFF_LINES, build_inline_model, load_diff, load_diff_with_context, render_inline_save,
        split_content_lines, truncate,
    };
    use crate::git::DiffLineKind;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn truncate_keeps_short_lines() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn split_preserves_crlf_and_final_newline() {
        let (lines, final_nl) = split_content_lines("a\r\nb\r\n");
        assert_eq!(lines, vec!["a\r".to_string(), "b\r".to_string()]);
        assert!(final_nl);
        // Rejoining reproduces the exact input.
        let mut out = lines.join("\n");
        if final_nl {
            out.push('\n');
        }
        assert_eq!(out, "a\r\nb\r\n");
    }

    #[test]
    fn split_handles_missing_final_newline_and_empty() {
        let (lines, final_nl) = split_content_lines("a\nb");
        assert_eq!(lines, vec!["a".to_string(), "b".to_string()]);
        assert!(!final_nl);
        let (empty, empty_nl) = split_content_lines("");
        assert!(empty.is_empty());
        assert!(empty_nl);
    }

    #[test]
    fn inline_model_anchors_removed_before_next_line() {
        use super::DiffLine;
        let diff = vec![
            DiffLine {
                kind: DiffLineKind::HunkHeader,
                old_lineno: None,
                new_lineno: None,
                content: "@@ -1,3 +1,3 @@".to_string(),
            },
            DiffLine {
                kind: DiffLineKind::Context,
                old_lineno: Some(1),
                new_lineno: Some(1),
                content: "keep".to_string(),
            },
            DiffLine {
                kind: DiffLineKind::Removed,
                old_lineno: Some(2),
                new_lineno: None,
                content: "old".to_string(),
            },
            DiffLine {
                kind: DiffLineKind::Added,
                old_lineno: None,
                new_lineno: Some(2),
                content: "new".to_string(),
            },
            DiffLine {
                kind: DiffLineKind::Context,
                old_lineno: Some(3),
                new_lineno: Some(3),
                content: "tail".to_string(),
            },
        ];
        let model = build_inline_model(&diff, 3);
        assert_eq!(model.added_lines, HashSet::from([1]));
        assert_eq!(
            model.old_linenos,
            vec![Some(1), None, Some(3)],
            "added lines keep no old number"
        );
        let removed = model.removed_before.get(&1).expect("removed anchors at 1");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].content, "old");
        assert!(model.hunks_before.contains_key(&0), "hunk anchors at start");
    }

    #[test]
    fn inline_model_fallback_skips_claimed_positions() {
        use super::DiffLine;
        // The first line claims base 0 through its new line number while
        // leaving `old_linenos[0]` as `None` (added line). A following line
        // without a new line number must fall back to base 1, not reuse 0.
        let diff = vec![
            DiffLine {
                kind: DiffLineKind::Added,
                old_lineno: None,
                new_lineno: Some(1),
                content: "new".to_string(),
            },
            DiffLine {
                kind: DiffLineKind::Context,
                old_lineno: Some(9),
                new_lineno: None,
                content: "fallback".to_string(),
            },
        ];
        let model = build_inline_model(&diff, 2);
        assert_eq!(model.old_linenos, vec![None, Some(9)]);
    }

    #[test]
    fn render_save_applies_edits_deletes_and_inserts() {
        let base = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let overrides = HashMap::from([(1, "B".to_string())]);
        let deleted = HashSet::from([0]);
        let inserted = HashMap::from([(2, vec!["x".to_string()]), (3, vec!["z".to_string()])]);
        let out = render_inline_save(&base, &overrides, &deleted, &inserted, true);
        assert_eq!(out, "B\nx\nc\nz\n");
    }

    #[test]
    fn render_save_restores_crlf_endings() {
        let base = vec!["a\r".to_string(), "b\r".to_string()];
        let overrides = HashMap::from([(0, "A".to_string())]);
        let inserted = HashMap::from([(1, vec!["x".to_string()])]);
        let out = render_inline_save(&base, &overrides, &HashSet::new(), &inserted, true);
        assert_eq!(out, "A\r\nx\r\nb\r\n");
    }

    #[test]
    fn render_save_preserves_missing_final_newline() {
        let base = vec!["a".to_string()];
        let out = render_inline_save(
            &base,
            &HashMap::new(),
            &HashSet::new(),
            &HashMap::new(),
            false,
        );
        assert_eq!(out, "a");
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
        crate::git::stage::stage_file(repo_path, std::path::Path::new("big.txt"))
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

        let minimal = load_diff_with_context(repo_path, None, std::path::Path::new("big.txt"), 1)
            .expect("diff must load");
        let full =
            load_diff_with_context(repo_path, None, std::path::Path::new("big.txt"), 100_000)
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

    #[test]
    fn large_diff_truncates_instead_of_failing() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path();
        git2::Repository::init(repo_path).expect("test repo must init");
        let line_count = MAX_DIFF_LINES + 600;
        let body: String = (1..=line_count).map(|n| format!("line {n}\n")).collect();
        std::fs::write(repo_path.join("huge.txt"), &body).expect("write must work");
        crate::git::stage::stage_file(repo_path, std::path::Path::new("huge.txt"))
            .expect("stage must work");
        crate::git::create_commit(repo_path, "add huge", "").expect("commit must work");

        let edited: String = (1..=line_count)
            .map(|n| {
                if n == line_count / 2 {
                    "changed line\n".to_string()
                } else {
                    format!("line {n}\n")
                }
            })
            .collect();
        std::fs::write(repo_path.join("huge.txt"), &edited).expect("write must work");

        // Full-context workdir diffs exceed the cap here. The user-abort from
        // `Diff::foreach` must surface as a truncated diff, not as
        // "failed to stream diff: no error".
        let lines = load_diff(repo_path, None, std::path::Path::new("huge.txt"))
            .expect("large diff must load without error");
        assert_eq!(lines.len(), MAX_DIFF_LINES + 1);
        let footer = lines.last().expect("truncated diff must have a footer");
        assert!(
            footer.content.contains("diff truncated at"),
            "last line must explain truncation, got: {}",
            footer.content
        );
    }
}
