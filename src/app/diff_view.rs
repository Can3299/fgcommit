//! Read-only diff layout: collapsing long unchanged runs into gaps.
//!
//! Ported from the master's `ui/diff_viewer.rs` so both the working-copy
//! tabs and the historic commit view share one gap-numbering scheme.
//! The inline-editor item layout (`build_inline_items`) arrives with
//! the Milestone 4 editing surface.

use crate::git::{DiffLine, DiffLineKind};
use std::collections::HashSet;

/// Lines kept visible at each edge of a collapsed gap.
pub const VISIBLE_EDGE_LINES: usize = 3;
/// Context runs longer than this collapse into an expandable gap.
pub const COLLAPSE_THRESHOLD: usize = 8;

/// One row of the read-only diff view: a real diff line or a clickable
/// per-hunk gap placeholder for hidden unchanged lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffViewItem<'a> {
    Line(&'a DiffLine),
    Gap {
        gap_index: usize,
        hidden_count: usize,
        old_start: Option<u32>,
        old_end: Option<u32>,
        new_start: Option<u32>,
        new_end: Option<u32>,
    },
}

/// Collapse long runs of context lines into per-hunk expandable gaps.
///
/// Only runs longer than [`COLLAPSE_THRESHOLD`] collapse; shorter runs
/// pass through untouched. Collapsible gaps are numbered in order
/// (`gap_index`) so the UI can track which ones are expanded via a
/// `HashSet<usize>`. An expanded gap emits every line with no
/// placeholder; a collapsed gap emits the first/last
/// [`VISIBLE_EDGE_LINES`] lines around a placeholder row.
pub fn collapse_diff_lines<'a>(
    lines: &'a [DiffLine],
    expanded: &HashSet<usize>,
) -> Vec<DiffViewItem<'a>> {
    let mut items = Vec::new();
    let mut gap_index = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].kind != DiffLineKind::Context {
            items.push(DiffViewItem::Line(&lines[i]));
            i += 1;
            continue;
        }
        let mut j = i;
        while j < lines.len() && lines[j].kind == DiffLineKind::Context {
            j += 1;
        }
        let run_len = j.saturating_sub(i);
        if run_len <= COLLAPSE_THRESHOLD {
            for line in &lines[i..j] {
                items.push(DiffViewItem::Line(line));
            }
        } else if expanded.contains(&gap_index) {
            for line in &lines[i..j] {
                items.push(DiffViewItem::Line(line));
            }
            gap_index += 1;
        } else {
            let edge = VISIBLE_EDGE_LINES.min(run_len);
            for line in &lines[i..i.saturating_add(edge)] {
                items.push(DiffViewItem::Line(line));
            }
            let hidden_start = i.saturating_add(edge);
            let hidden_end = j.saturating_sub(edge);
            let (old_start, old_end, new_start, new_end) =
                hidden_line_range(&lines[hidden_start..hidden_end]);
            items.push(DiffViewItem::Gap {
                gap_index,
                hidden_count: hidden_end.saturating_sub(hidden_start),
                old_start,
                old_end,
                new_start,
                new_end,
            });
            let tail_start = j.saturating_sub(edge);
            for line in &lines[tail_start..j] {
                items.push(DiffViewItem::Line(line));
            }
            gap_index += 1;
        }
        i = j;
    }
    items
}

/// Old/new line numbers bounding a hidden slice (both ends inclusive).
fn hidden_line_range(hidden: &[DiffLine]) -> (Option<u32>, Option<u32>, Option<u32>, Option<u32>) {
    let mut old_start = None;
    let mut old_end = None;
    let mut new_start = None;
    let mut new_end = None;
    for line in hidden {
        if old_start.is_none() {
            old_start = line.old_lineno;
        }
        if new_start.is_none() {
            new_start = line.new_lineno;
        }
        if line.old_lineno.is_some() {
            old_end = line.old_lineno;
        }
        if line.new_lineno.is_some() {
            new_end = line.new_lineno;
        }
    }
    (old_start, old_end, new_start, new_end)
}

/// One rendered row of the inline working-copy editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineItem {
    /// Read-only hunk header anchored before a base position.
    Hunk { anchor: usize, pos: usize },
    /// Read-only removed line anchored before a base position.
    Removed { anchor: usize, pos: usize },
    /// Editable base-file line.
    File { base_idx: usize },
    /// Editable inserted line anchored before a base position.
    Extra { anchor: usize, id: u32 },
    /// Collapsed run of unchanged context lines (hidden base indexes).
    Gap {
        gap_index: usize,
        hidden: Vec<usize>,
    },
}

/// Lay out the tab model into render rows with collapsible context gaps.
///
/// Context lines collapse exactly like the historic view; added, edited
/// and inserted lines always stay visible, while absorbed (merged away)
/// lines are hidden. Gaps are numbered in order so `expanded_gaps`
/// toggles stay stable. (Master `build_inline_items`, verbatim logic.)
pub fn build_inline_items(tab: &crate::app::state::DiffTab) -> Vec<InlineItem> {
    let mut items = Vec::new();
    let mut gap_index = 0usize;
    let mut run: Vec<usize> = Vec::new();
    let base_len = tab.base_lines.len();

    let flush_run = |run: &mut Vec<usize>, items: &mut Vec<InlineItem>, gap_index: &mut usize| {
        if run.len() <= COLLAPSE_THRESHOLD {
            items.extend(run.drain(..).map(|base_idx| InlineItem::File { base_idx }));
        } else if tab.expanded_gaps.contains(gap_index) {
            items.extend(run.drain(..).map(|base_idx| InlineItem::File { base_idx }));
            *gap_index += 1;
        } else {
            let edge = VISIBLE_EDGE_LINES.min(run.len());
            items.extend(
                run.drain(..edge)
                    .map(|base_idx| InlineItem::File { base_idx }),
            );
            let hidden: Vec<usize> = run.drain(..run.len().saturating_sub(edge)).collect();
            items.push(InlineItem::Gap {
                gap_index: *gap_index,
                hidden,
            });
            *gap_index += 1;
            items.extend(run.drain(..).map(|base_idx| InlineItem::File { base_idx }));
        }
    };

    // Whether a base line hides inside a collapsed gap.
    let collapsible = |base_idx: usize| -> bool {
        !tab.deleted_lines.contains(&base_idx)
            && !tab.added_lines.contains(&base_idx)
            && !tab.line_overrides.contains_key(&base_idx)
            && !tab.inserted_before.contains_key(&base_idx)
    };

    for anchor in 0..=base_len {
        let absorbed = anchor < base_len && tab.deleted_lines.contains(&anchor);
        let has_anchors = tab.hunks_before.contains_key(&anchor)
            || tab.removed_before.contains_key(&anchor)
            || tab.inserted_before.contains_key(&anchor);
        let file_breaks = anchor < base_len && !absorbed && !collapsible(anchor);
        if has_anchors || file_breaks {
            flush_run(&mut run, &mut items, &mut gap_index);
            if let Some(hunks) = tab.hunks_before.get(&anchor) {
                for (pos, _) in hunks.iter().enumerate() {
                    items.push(InlineItem::Hunk { anchor, pos });
                }
            }
            if let Some(removed) = tab.removed_before.get(&anchor) {
                for (pos, _) in removed.iter().enumerate() {
                    items.push(InlineItem::Removed { anchor, pos });
                }
            }
            if let Some(extras) = tab.inserted_before.get(&anchor) {
                for extra in extras {
                    items.push(InlineItem::Extra {
                        anchor,
                        id: extra.id,
                    });
                }
            }
            if anchor < base_len && !absorbed {
                items.push(InlineItem::File { base_idx: anchor });
            }
        } else if anchor < base_len && !absorbed {
            run.push(anchor);
        }
    }
    flush_run(&mut run, &mut items, &mut gap_index);
    items
}

/// Old/new line numbers bounding hidden base lines (both ends inclusive).
pub fn inline_gap_range(
    tab: &crate::app::state::DiffTab,
    hidden: &[usize],
) -> (Option<u32>, Option<u32>, Option<u32>, Option<u32>) {
    let mut old_start = None;
    let mut old_end = None;
    let mut new_start = None;
    let mut new_end = None;
    for base_idx in hidden {
        let new_no = u32::try_from(base_idx.saturating_add(1)).ok();
        if new_start.is_none() {
            new_start = new_no;
        }
        new_end = new_no;
        let old_no = tab.old_linenos.get(*base_idx).copied().flatten();
        if old_start.is_none() {
            old_start = old_no;
        }
        if old_no.is_some() {
            old_end = old_no;
        }
    }
    (old_start, old_end, new_start, new_end)
}

#[cfg(test)]
mod tests {
    use super::{
        COLLAPSE_THRESHOLD, DiffViewItem, InlineItem, VISIBLE_EDGE_LINES, build_inline_items,
        collapse_diff_lines,
    };
    use crate::app::state::DiffTab;
    use crate::git::{DiffLine, DiffLineKind, build_inline_model};
    use std::collections::HashSet;

    fn context_line(n: u32) -> DiffLine {
        DiffLine {
            kind: DiffLineKind::Context,
            old_lineno: Some(n),
            new_lineno: Some(n),
            content: format!("line {n}"),
        }
    }

    fn added_line(n: u32) -> DiffLine {
        DiffLine {
            kind: DiffLineKind::Added,
            old_lineno: None,
            new_lineno: Some(n),
            content: format!("added {n}"),
        }
    }

    #[test]
    fn short_context_runs_pass_through() {
        let lines = vec![context_line(1), context_line(2), added_line(3)];
        let items = collapse_diff_lines(&lines, &HashSet::new());
        assert_eq!(items.len(), 3);
        assert!(items.iter().all(|i| matches!(i, DiffViewItem::Line(_))));
    }

    #[test]
    fn long_context_run_collapses_into_one_gap() {
        let lines: Vec<DiffLine> = (1..=20).map(context_line).collect();
        let items = collapse_diff_lines(&lines, &HashSet::new());
        let gaps: Vec<_> = items
            .iter()
            .filter_map(|i| match *i {
                DiffViewItem::Gap {
                    gap_index,
                    hidden_count,
                    old_start,
                    ..
                } => Some((gap_index, hidden_count, old_start)),
                DiffViewItem::Line(_) => None,
            })
            .collect();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].0, 0);
        assert_eq!(gaps[0].1, 20usize.saturating_sub(VISIBLE_EDGE_LINES * 2));
        assert_eq!(gaps[0].2, Some(4));
        // 3 leading + gap + 3 trailing.
        assert_eq!(items.len(), VISIBLE_EDGE_LINES * 2 + 1);
    }

    #[test]
    fn expanded_gap_shows_all_lines_without_placeholder() {
        let lines: Vec<DiffLine> = (1..=COLLAPSE_THRESHOLD as u32 + 5)
            .map(context_line)
            .collect();
        let mut expanded = HashSet::new();
        expanded.insert(0);
        let items = collapse_diff_lines(&lines, &expanded);
        let line_count = items
            .iter()
            .filter(|i| matches!(i, DiffViewItem::Line(_)))
            .count();
        assert_eq!(line_count, lines.len());
        assert!(items.iter().all(|i| matches!(i, DiffViewItem::Line(_))));
    }

    fn inline_tab(base_len: usize, diff: Vec<DiffLine>) -> DiffTab {
        let mut tab = DiffTab::new(std::path::PathBuf::from("demo.txt"));
        tab.base_lines = (1..=base_len).map(|n| format!("line {n}")).collect();
        tab.final_newline = true;
        tab.content_loaded = true;
        tab.diff_lines = diff;
        tab.diff_loaded = true;
        let model = build_inline_model(&tab.diff_lines, base_len);
        tab.added_lines = model.added_lines;
        tab.old_linenos = model.old_linenos;
        tab.removed_before = model.removed_before;
        tab.hunks_before = model.hunks_before;
        tab
    }

    #[test]
    fn inline_long_context_collapses_with_edges() {
        let base = 20usize;
        let diff: Vec<DiffLine> = (1..=20).map(|n| context_line(n as u32)).collect();
        let tab = inline_tab(base, diff);
        let items = build_inline_items(&tab);
        let gaps: Vec<_> = items
            .iter()
            .filter_map(|i| match i {
                InlineItem::Gap { gap_index, hidden } => Some((*gap_index, hidden.len())),
                _ => None,
            })
            .collect();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].0, 0);
        assert_eq!(gaps[0].1, base.saturating_sub(VISIBLE_EDGE_LINES * 2));
    }

    #[test]
    fn inline_edited_line_breaks_collapse_and_stays_visible() {
        let base = 20usize;
        let diff: Vec<DiffLine> = (1..=20).map(|n| context_line(n as u32)).collect();
        let mut tab = inline_tab(base, diff);
        tab.line_overrides.insert(10, "edited".to_string());
        let items = build_inline_items(&tab);
        assert!(
            items.contains(&InlineItem::File { base_idx: 10 }),
            "edited line must stay visible"
        );
        let gaps = items
            .iter()
            .filter(|i| matches!(i, InlineItem::Gap { .. }))
            .count();
        assert_eq!(gaps, 2, "edit splits the run into two gaps");
    }

    #[test]
    fn inline_absorbed_line_is_hidden() {
        let diff: Vec<DiffLine> = (1..=5).map(|n| context_line(n as u32)).collect();
        let mut tab = inline_tab(5, diff);
        tab.deleted_lines.insert(2);
        let items = build_inline_items(&tab);
        assert!(!items.contains(&InlineItem::File { base_idx: 2 }));
        assert!(items.contains(&InlineItem::File { base_idx: 1 }));
    }

    #[test]
    fn gaps_are_numbered_in_order() {
        let mut lines = Vec::new();
        for n in 1..=20 {
            lines.push(context_line(n));
        }
        lines.push(added_line(21));
        for n in 22..=42 {
            lines.push(context_line(n));
        }
        let items = collapse_diff_lines(&lines, &HashSet::new());
        let gap_ids: Vec<usize> = items
            .iter()
            .filter_map(|i| match *i {
                DiffViewItem::Gap { gap_index, .. } => Some(gap_index),
                DiffViewItem::Line(_) => None,
            })
            .collect();
        assert_eq!(gap_ids, vec![0, 1]);
    }
}
