//! Partial staging: stage individual added/removed lines (and, through
//! them, whole hunks) instead of the whole file.
//!
//! The unstaged diff (index → workdir) is recomputed with the usual
//! 3-line context, a patch buffer containing only the selected lines is
//! assembled — unselected removals become context lines, unselected
//! additions are dropped, hunk counts are recomputed — and libgit2
//! applies that patch to the index only (`ApplyLocation::Index`). The
//! workdir file is never touched.
//!
//! Patch construction works on raw bytes so files whose lines are not
//! valid UTF-8 stage faithfully.

use anyhow::{Context, Result};
use git2::{ApplyLocation, DiffOptions, Repository};
use std::collections::HashSet;
use std::path::Path;

/// Lines chosen for partial staging, keyed by line number in the
/// unstaged diff: `added` holds new-side numbers, `removed` old-side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineSelection {
    pub added: HashSet<u32>,
    pub removed: HashSet<u32>,
}

impl LineSelection {
    pub fn new(added: &[u32], removed: &[u32]) -> Self {
        LineSelection {
            added: added.iter().copied().collect(),
            removed: removed.iter().copied().collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    pub fn len(&self) -> usize {
        self.added.len() + self.removed.len()
    }
}

/// Stage the selected unstaged lines of one file. Returns how many
/// `+`/`-` lines were staged.
pub fn stage_selected_lines(
    repo_path: &Path,
    rel_path: &Path,
    selection: &LineSelection,
) -> Result<usize> {
    if selection.is_empty() {
        return Err(anyhow::anyhow!("no lines selected for partial staging"));
    }
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let index = repo.index().context("failed to read git index")?;

    let mut opts = DiffOptions::new();
    opts.context_lines(3)
        .interhunk_lines(3)
        .minimal(true)
        .disable_pathspec_match(true)
        .pathspec(rel_path);
    let diff = repo
        .diff_index_to_workdir(Some(&index), Some(&mut opts))
        .context("failed to compute unstaged diff")?;

    let mut deltas = diff.deltas();
    let delta = deltas.next().context("no unstaged changes for this file")?;
    if deltas.next().is_some() {
        return Err(anyhow::anyhow!(
            "partial staging is not supported when a diff touches multiple paths"
        ));
    }
    match delta.status() {
        git2::Delta::Renamed | git2::Delta::Typechange => {
            return Err(anyhow::anyhow!(
                "partial staging is not supported for renames or type changes; stage the whole file"
            ));
        }
        _ => {}
    }
    if delta.flags().contains(git2::DiffFlags::BINARY) {
        return Err(anyhow::anyhow!(
            "partial staging is not supported for binary files"
        ));
    }

    let mut patch = git2::Patch::from_diff(&diff, 0)
        .context("failed to build patch")?
        .context("binary or content-free diff cannot be partially staged")?;
    let patch_buf = patch.to_buf().context("failed to render patch")?;
    let (patch_bytes, staged) =
        build_partial_patch(&patch_buf, selection).context("failed to assemble partial patch")?;
    if staged == 0 {
        return Err(anyhow::anyhow!(
            "selection does not match any unstaged change in {} (the diff may have changed; reload it)",
            rel_path.display()
        ));
    }
    let partial =
        git2::Diff::from_buffer(&patch_bytes).context("failed to parse partial staging patch")?;
    repo.apply(&partial, ApplyLocation::Index, None)
        .context("failed to apply partial patch to the index")?;
    Ok(staged)
}

/// Convenience wrapper taking raw line-number slices.
#[allow(dead_code)] // exercised by tests; the UI uses `stage_selected_lines`
pub fn stage_lines(
    repo_path: &Path,
    rel_path: &Path,
    added: &[u32],
    removed: &[u32],
) -> Result<usize> {
    stage_selected_lines(repo_path, rel_path, &LineSelection::new(added, removed))
}

/// Parse `@@ -old[,count] +new[,count] @@` returning
/// (old_start, old_count, new_start, new_count, byte index just past
/// the closing `@@`).
fn parse_hunk_header(line: &[u8]) -> Option<(u32, u32, u32, u32, usize)> {
    // Lossy is safe here: the `@@ -a,b +c,d @@` prefix is pure ASCII, so
    // byte offsets computed on the lossy view match the original line.
    let text = String::from_utf8_lossy(line);
    let after_open = text.strip_prefix("@@")?;
    let close_at = after_open.find("@@")?;
    let mut ranges = after_open[..close_at].split_whitespace();
    let old_part = ranges.next()?;
    let new_part = ranges.next()?;
    let parse_range = |part: &str, sign: char| -> Option<(u32, u32)> {
        let numbers = part.strip_prefix(sign)?;
        match numbers.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((numbers.parse().ok()?, 1)),
        }
    };
    let (old_start, old_count) = parse_range(old_part, '-')?;
    let (new_start, new_count) = parse_range(new_part, '+')?;
    // 2 (`@@`) + close_at + 2 (closing `@@`).
    Some((old_start, old_count, new_start, new_count, close_at + 4))
}

/// Assemble the subset patch for `selection`. Returns the patch bytes
/// and the number of `+`/`-` lines staged.
fn build_partial_patch(patch: &[u8], selection: &LineSelection) -> Result<(Vec<u8>, usize)> {
    // Split into lines without terminators; membership of a trailing
    // newline is normalized away (the result always ends with one).
    let mut lines: Vec<&[u8]> = patch.split(|b| *b == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut idx = 0usize;
    // File header: everything before the first hunk header.
    while idx < lines.len() && !lines[idx].starts_with(b"@@") {
        out.push(lines[idx].to_vec());
        idx += 1;
    }
    if idx >= lines.len() {
        return Err(anyhow::anyhow!("no hunks in patch"));
    }

    let mut staged = 0usize;
    while idx < lines.len() {
        let (old_start, _old_count, new_start, _new_count, header_rest_at) =
            parse_hunk_header(lines[idx]).context("malformed hunk header in patch")?;
        let header_suffix: Vec<u8> = lines[idx][header_rest_at..].to_vec();
        idx += 1;

        let mut body: Vec<Vec<u8>> = Vec::new();
        let mut old_lineno = old_start;
        let mut new_lineno = new_start;
        let mut old_out: u32 = 0;
        let mut new_out: u32 = 0;
        let mut last_emitted = false;
        while idx < lines.len() && !lines[idx].starts_with(b"@@") {
            let line = lines[idx];
            idx += 1;
            if line.is_empty() {
                // Tolerate bare empty lines as empty context.
                body.push(vec![b' ']);
                old_out += 1;
                new_out += 1;
                old_lineno += 1;
                new_lineno += 1;
                last_emitted = true;
                continue;
            }
            match line[0] {
                b' ' => {
                    body.push(line.to_vec());
                    old_out += 1;
                    new_out += 1;
                    old_lineno += 1;
                    new_lineno += 1;
                    last_emitted = true;
                }
                b'+' => {
                    if selection.added.contains(&new_lineno) {
                        body.push(line.to_vec());
                        new_out += 1;
                        staged += 1;
                        last_emitted = true;
                    } else {
                        last_emitted = false;
                    }
                    new_lineno += 1;
                }
                b'-' => {
                    if selection.removed.contains(&old_lineno) {
                        body.push(line.to_vec());
                        old_out += 1;
                        staged += 1;
                        last_emitted = true;
                    } else {
                        // Keep the line unchanged in the index: it
                        // becomes context in the partial patch.
                        let mut context = vec![b' '];
                        context.extend_from_slice(&line[1..]);
                        body.push(context);
                        old_out += 1;
                        new_out += 1;
                        last_emitted = true;
                    }
                    old_lineno += 1;
                }
                b'\\' => {
                    if last_emitted {
                        body.push(line.to_vec());
                    }
                }
                _ => {
                    return Err(anyhow::anyhow!("unexpected patch line prefix"));
                }
            }
        }
        if old_out == 0 && new_out == 0 {
            continue;
        }
        let mut header =
            format!("@@ -{old_start},{old_out} +{new_start},{new_out} @@").into_bytes();
        header.extend_from_slice(&header_suffix);
        out.push(header);
        out.extend(body);
    }

    let mut bytes = out.join(&b'\n');
    bytes.push(b'\n');
    Ok((bytes, staged))
}

#[cfg(test)]
mod tests {
    use super::{LineSelection, build_partial_patch};

    fn patch() -> Vec<u8> {
        b"diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n ctx\n-old\n+new\n tail\n".to_vec()
    }

    #[test]
    fn no_selection_stages_nothing() {
        let (bytes, staged) =
            build_partial_patch(&patch(), &LineSelection::default()).expect("patch must build");
        assert_eq!(staged, 0);
        // The hunk survives as pure context.
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(text.contains("@@ -1,3 +1,3 @@"), "{text}");
        assert!(text.contains(" old\n"), "{text}");
        assert!(!text.contains("+new"), "{text}");
    }

    #[test]
    fn added_only_selection_drops_removal_to_context() {
        let selection = LineSelection::new(&[2], &[]);
        let (bytes, staged) = build_partial_patch(&patch(), &selection).expect("build");
        assert_eq!(staged, 1);
        let text = String::from_utf8(bytes).expect("utf8");
        // New side gains the added line while the unselected removal
        // stays as context: 3 old lines, 4 new lines.
        assert!(text.contains("@@ -1,3 +1,4 @@"), "{text}");
        assert!(text.contains("+new\n"), "{text}");
    }

    #[test]
    fn removed_only_selection_counts() {
        let selection = LineSelection::new(&[], &[2]);
        let (bytes, staged) = build_partial_patch(&patch(), &selection).expect("build");
        assert_eq!(staged, 1);
        let text = String::from_utf8(bytes).expect("utf8");
        // New side loses the added line: 2 lines (ctx + tail).
        assert!(text.contains("@@ -1,3 +1,2 @@"), "{text}");
    }

    #[test]
    fn both_sides_selection_keeps_counts() {
        let selection = LineSelection::new(&[2], &[2]);
        let (bytes, staged) = build_partial_patch(&patch(), &selection).expect("build");
        assert_eq!(staged, 2);
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(text.contains("@@ -1,3 +1,3 @@"), "{text}");
        assert!(text.contains("-old\n+new\n"), "{text}");
    }
}
