//! Right-hand tabbed diff viewer with a per-file editor.
//!
//! Each tab streams its diff as colored rows (lazy inside a `scrollable`)
//! and can reveal an editable `text_editor` so file contents can be changed
//! without leaving the app.

use crate::app::Message;
use crate::app::state::DiffTab;
use crate::app::styles::{self, added_background, hunk_background, removed_background};
use crate::git::{DiffLine, DiffLineKind};
use iced::widget::{button, column, container, row, scrollable, text, text_editor};
use iced::{Background, Element, Fill};
use std::collections::HashSet;

/// Lines kept visible at each edge of a collapsed gap.
pub const VISIBLE_EDGE_LINES: usize = 3;
/// Context runs longer than this collapse into an expandable gap.
pub const COLLAPSE_THRESHOLD: usize = 8;

/// Style tag for a diff row background.
enum RowTone {
    Added,
    Removed,
    Hunk,
    Plain,
}

fn tone_of(kind: DiffLineKind) -> RowTone {
    match kind {
        DiffLineKind::Added => RowTone::Added,
        DiffLineKind::Removed => RowTone::Removed,
        DiffLineKind::HunkHeader | DiffLineKind::Binary => RowTone::Hunk,
        DiffLineKind::Context => RowTone::Plain,
    }
}

fn background_of(tone: &RowTone) -> Option<Background> {
    match tone {
        RowTone::Added => Some(added_background()),
        RowTone::Removed => Some(removed_background()),
        RowTone::Hunk => Some(hunk_background()),
        RowTone::Plain => None,
    }
}

fn sign_of(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Added => "+",
        DiffLineKind::Removed => "-",
        DiffLineKind::Context => " ",
        DiffLineKind::HunkHeader | DiffLineKind::Binary => "═",
    }
}

/// One row in the collapsed diff view: either a real diff line or a
/// clickable per-hunk gap placeholder for hidden unchanged lines.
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
/// Only runs longer than [`COLLAPSE_THRESHOLD`] collapse; shorter runs pass
/// through untouched. Collapsible gaps are numbered in order (`gap_index`)
/// so the UI can track which ones are expanded via a `HashSet<usize>`.
/// An expanded gap emits every line with no placeholder; a collapsed gap
/// emits the first/last [`VISIBLE_EDGE_LINES`] lines around a placeholder row.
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

/// Clickable gap row showing how many unchanged lines are hidden.
///
/// It spans the full width like a regular diff row and uses the blue hunk
/// tone so it reads as part of the diff.
pub fn gap_row(
    hidden_count: usize,
    old_start: Option<u32>,
    old_end: Option<u32>,
    new_start: Option<u32>,
    new_end: Option<u32>,
    toggle: Message,
) -> Element<'static, Message> {
    let range = match (old_start, old_end, new_start, new_end) {
        (Some(old_a), Some(old_b), Some(new_a), Some(new_b)) => {
            format!(" (old {old_a}-{old_b}, new {new_a}-{new_b})")
        }
        _ => String::new(),
    };
    let label = format!("Show {hidden_count} hidden lines{range}");
    let content = row![
        text("     ").size(11),
        text("     ").size(11),
        text("═")
            .size(12)
            .color(styles::status_color(crate::git::FileChangeKind::Renamed)),
        text(label).size(12).color(styles::text_primary()),
    ]
    .spacing(8);
    button(content)
        .style(styles::hunk_gap_button)
        .on_press(toggle)
        .padding([2, 8])
        .width(Fill)
        .into()
}

/// Render a single diff line as `old | new | sign | content`.
pub(crate) fn diff_row(line: &DiffLine) -> Element<'_, Message> {
    let tone = tone_of(line.kind);
    let old = line
        .old_lineno
        .map_or("    ".to_string(), |n| format!("{n:>4}"));
    let new = line
        .new_lineno
        .map_or("    ".to_string(), |n| format!("{n:>4}"));

    let (sign_color, code_color) = match tone {
        RowTone::Added => (
            styles::status_color(crate::git::FileChangeKind::Added),
            styles::text_primary(),
        ),
        RowTone::Removed => (
            styles::status_color(crate::git::FileChangeKind::Deleted),
            styles::text_primary(),
        ),
        RowTone::Hunk => (
            styles::status_color(crate::git::FileChangeKind::Renamed),
            styles::text_muted(),
        ),
        RowTone::Plain => (styles::text_muted(), styles::text_muted()),
    };

    let content = row![
        text(old).size(11).color(styles::text_muted()),
        text(new).size(11).color(styles::text_muted()),
        text(sign_of(line.kind)).size(12).color(sign_color),
        text(&line.content).size(12).color(code_color),
    ]
    .spacing(8);

    match background_of(&tone) {
        Some(background) => container(content)
            .padding([2, 8])
            .width(Fill)
            .style(move |_| styles::diff_row(background))
            .into(),
        None => container(content).padding([2, 8]).width(Fill).into(),
    }
}

/// Render the tab bar (closable tabs).
fn tab_bar(tabs: &[DiffTab], active: Option<usize>) -> Element<'_, Message> {
    if tabs.is_empty() {
        return container(
            text("No file selected. Click a file on the left.")
                .size(13)
                .color(styles::text_muted()),
        )
        .padding(10)
        .into();
    }
    let mut bar = row![].spacing(6);
    for (index, tab) in tabs.iter().enumerate() {
        let is_active = Some(index) == active;
        let label = if is_active {
            format!("● {}", tab.title())
        } else {
            tab.title()
        };
        let tab_style = if is_active {
            styles::tab_active
        } else {
            styles::tab_inactive
        };
        let select = button(text(label).size(12))
            .style(tab_style)
            .on_press(Message::TabSelected(index))
            .padding([6, 12]);
        let close = button(text("×").size(13))
            .style(styles::close_button)
            .on_press(Message::TabClosed(index))
            .padding([6, 9]);
        bar = bar.push(
            container(row![select, close].spacing(2))
                .padding(0)
                .style(styles::row_card),
        );
    }
    scrollable(bar)
        .direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::default(),
        ))
        .into()
}

/// Render the active tab: diff lines + collapsible file editor.
fn active_tab_view(tab: &DiffTab, tab_index: usize, busy: bool) -> Element<'_, Message> {
    let path_label = text(tab.path.to_string_lossy().into_owned())
        .size(13)
        .color(styles::text_primary());

    let toggle_label = if tab.editor_visible {
        "Hide editor"
    } else {
        "Edit file"
    };
    let toggle = button(text(toggle_label).size(12))
        .style(styles::soft_button)
        .on_press(Message::ToggleEditor(tab_index))
        .padding([6, 12]);

    let mut content = column![row![path_label, toggle].spacing(10)].spacing(10);

    if !tab.diff_loaded {
        content = content.push(text("Loading diff...").size(13).color(styles::text_muted()));
    } else if tab.diff_lines.is_empty() {
        content = content.push(
            text("No textual diff for this file.")
                .size(13)
                .color(styles::text_muted()),
        );
    } else {
        let mut lines = column![].spacing(2);
        // Full-context diff collapsed client-side into per-hunk gaps.
        for item in collapse_diff_lines(&tab.diff_lines, &tab.expanded_gaps) {
            match item {
                DiffViewItem::Line(line) => {
                    lines = lines.push(diff_row(line));
                }
                DiffViewItem::Gap {
                    gap_index,
                    hidden_count,
                    old_start,
                    old_end,
                    new_start,
                    new_end,
                } => {
                    lines = lines.push(gap_row(
                        hidden_count,
                        old_start,
                        old_end,
                        new_start,
                        new_end,
                        Message::ToggleDiffGap(tab_index, gap_index),
                    ));
                }
            }
        }
        content = content.push(scrollable(lines).height(Fill).spacing(2));
    }

    if tab.editor_visible {
        let editor = if tab.content_loaded {
            text_editor(&tab.editor)
                .height(220)
                .style(styles::rounded_editor)
                .on_action(move |action| Message::FileEditorEdited(tab_index, action))
        } else {
            text_editor(&tab.editor)
                .height(220)
                .style(styles::rounded_editor)
        };
        let dirty = text(if tab.editor_dirty {
            "Modified — unsaved"
        } else {
            "No unsaved edits"
        })
        .size(12)
        .color(if tab.editor_dirty {
            styles::status_color(crate::git::FileChangeKind::Modified)
        } else {
            styles::text_muted()
        });
        let save = button(text("Save file").size(12))
            .style(styles::primary_button)
            .on_press_maybe((!busy && tab.editor_dirty).then_some(Message::SaveFile(tab_index)))
            .padding([7, 16]);
        content = content.push(
            column![
                row![dirty, save]
                    .spacing(10)
                    .align_y(iced::Alignment::Center),
                editor
            ]
            .spacing(8),
        );
    }

    container(content)
        .padding(14)
        .width(Fill)
        .height(Fill)
        .style(styles::card)
        .into()
}

pub fn view(tabs: &[DiffTab], active: Option<usize>, busy: bool) -> Element<'_, Message> {
    let bar = tab_bar(tabs, active);
    let body: Element<'_, Message> = match active.and_then(|i| tabs.get(i)) {
        Some(tab) => {
            let index = active.unwrap_or(0);
            active_tab_view(tab, index, busy)
        }
        None => container(
            text("Select a file to preview its diff.")
                .size(13)
                .color(styles::text_muted()),
        )
        .padding(14)
        .width(Fill)
        .style(styles::card)
        .into(),
    };

    container(column![bar, body].spacing(10))
        .padding(6)
        .width(Fill)
        .height(Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::{COLLAPSE_THRESHOLD, DiffViewItem, VISIBLE_EDGE_LINES, collapse_diff_lines};
    use crate::git::{DiffLine, DiffLineKind};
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
