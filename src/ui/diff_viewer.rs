//! Right-hand tabbed inline diff editor.
//!
//! Each tab renders the workdir file as editable rows annotated with diff
//! info (added tint, removed anchors, hunk headers, collapsible context
//! gaps). Every line except removed ones is edited in place with single-line
//! `text_editor` rows, so Enter splits lines and Backspace at a line start
//! merges or deletes them exactly like a normal text editor. The toolbar
//! holds icon-only actions mirroring the change list: expand all,
//! stage/unstage, discard and save.

use crate::app::Message;
use crate::app::state::{DiffTab, RowKey};
use crate::app::styles::{self, added_background, hunk_background, removed_background};
use crate::git::{DiffLine, DiffLineKind, FileStatus, is_binary_diff, is_truncated_diff};
use iced::widget::{button, column, container, row, scrollable, text, text_editor, tooltip};
use iced::{Background, Element, Fill};
use std::collections::HashSet;
use std::path::Path;

/// Lines kept visible at each edge of a collapsed gap.
pub const VISIBLE_EDGE_LINES: usize = 3;
/// Context runs longer than this collapse into an expandable gap.
pub const COLLAPSE_THRESHOLD: usize = 8;

/// Icon-only toolbar glyphs (same set as the change list, no extra font).
const EXPAND_ICON: &str = "\u{2195}";
const STAGE_ICON: &str = "+";
const UNSTAGE_ICON: &str = "\u{2212}";
const DISCARD_ICON: &str = "\u{d7}";
const CONFIRM_ICON: &str = "?";
const SAVE_ICON: &str = "\u{2193}";
const ADD_LINE_ICON: &str = "+";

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

/// One row in the collapsed historic diff view: either a real diff line or a
/// clickable per-hunk gap placeholder for hidden unchanged lines.
///
/// Kept for the read-only historic commit view (`commit_detail`).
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
///
/// Used by the read-only historic commit view.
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
    .spacing(4);
    button(content)
        .style(styles::hunk_gap_button)
        .on_press(toggle)
        .padding([2, 8])
        .width(Fill)
        .into()
}

/// Render a single read-only diff line as `old | new | sign | content`.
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
    .spacing(4);

    match background_of(&tone) {
        Some(background) => container(content)
            .padding([2, 8])
            .width(Fill)
            .style(move |_| styles::diff_row(background))
            .into(),
        None => container(content).padding([2, 8]).width(Fill).into(),
    }
}

// ---------------------------------------------------------------------------
// Inline editor items
// ---------------------------------------------------------------------------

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
/// Context lines collapse exactly like the historic view; added, edited and
/// inserted lines always stay visible, while absorbed (merged away) lines are
/// hidden. Gaps are numbered in order so `expanded_gaps` toggles stay stable.
pub fn build_inline_items(tab: &DiffTab) -> Vec<InlineItem> {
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
fn inline_gap_range(
    tab: &DiffTab,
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

/// Wrap an icon button with a hover tooltip.
fn with_tooltip<'a>(content: Element<'a, Message>, tip: &'a str) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(tip).size(12))
            .padding(6)
            .style(styles::tooltip_bubble),
        tooltip::Position::Top,
    )
    .into()
}

fn gutter_no(number: Option<u32>) -> String {
    number.map_or("    ".to_string(), |n| format!("{n:>4}"))
}

/// Stable widget id for a row editor, so Enter/Backspace can move focus to
/// the split or merged row.
pub fn row_widget_id(tab_index: usize, key: RowKey) -> iced::widget::Id {
    let suffix = match key {
        RowKey::Base(idx) => format!("b{idx}"),
        RowKey::Extra { anchor, id } => format!("x{anchor}-{id}"),
    };
    iced::widget::Id::from(format!("fgc-inline-{tab_index}-{suffix}"))
}

/// Single-line row editor bound to a row key.
///
/// `content` is the tab's stored editor for `key` (the update loop keeps the
/// single-line invariant). Enter, Backspace and Delete arrive as
/// `text_editor::Action`s through `Message::RowAction`, giving normal-editor
/// line split/merge behavior.
fn row_editor<'a>(
    tab_index: usize,
    key: RowKey,
    content: &'a text_editor::Content,
) -> Element<'a, Message> {
    text_editor(content)
        .id(row_widget_id(tab_index, key))
        .size(12)
        .padding(2)
        .style(styles::inline_editor)
        .on_action(move |action| Message::RowAction(tab_index, key, action))
        .into()
}

/// Editable file row: gutter, sign and inline editor (no buttons — Enter
/// splits the line, Backspace at the line start merges or deletes it).
fn editable_file_row(tab: &DiffTab, tab_index: usize, base_idx: usize) -> Element<'_, Message> {
    let added = tab.added_lines.contains(&base_idx);
    let edited = tab.line_overrides.contains_key(&base_idx);
    let Some(content) = tab.row_contents.get(&RowKey::Base(base_idx)) else {
        return readonly_file_row(tab, base_idx);
    };

    let sign = if added { "+" } else { " " };
    let sign_color = if edited {
        styles::accent()
    } else if added {
        styles::status_color(crate::git::FileChangeKind::Added)
    } else {
        styles::text_muted()
    };

    let new_no = u32::try_from(base_idx.saturating_add(1)).ok();
    let old_no = tab.old_linenos.get(base_idx).copied().flatten();

    let content = row![
        text(gutter_no(old_no)).size(11).color(styles::text_muted()),
        text(gutter_no(new_no)).size(11).color(styles::text_muted()),
        text(sign).size(12).color(sign_color),
        container(row_editor(tab_index, RowKey::Base(base_idx), content)).width(Fill),
    ]
    .spacing(4)
    .align_y(iced::Alignment::Center);

    if added {
        container(content)
            .padding([2, 8])
            .width(Fill)
            .style(move |_| styles::diff_row(added_background()))
            .into()
    } else {
        container(content).padding([2, 8]).width(Fill).into()
    }
}

/// Read-only file row for tabs that cannot be edited inline.
fn readonly_file_row(tab: &DiffTab, base_idx: usize) -> Element<'_, Message> {
    let added = tab.added_lines.contains(&base_idx);
    let value = tab.base_lines.get(base_idx).map_or("", String::as_str);
    let new_no = u32::try_from(base_idx.saturating_add(1)).ok();
    let old_no = tab.old_linenos.get(base_idx).copied().flatten();
    let (sign, sign_color) = if added {
        ("+", styles::status_color(crate::git::FileChangeKind::Added))
    } else {
        (" ", styles::text_muted())
    };

    let content = row![
        text(gutter_no(old_no)).size(11).color(styles::text_muted()),
        text(gutter_no(new_no)).size(11).color(styles::text_muted()),
        text(sign).size(12).color(sign_color),
        text(value).size(12).color(styles::text_primary()),
    ]
    .spacing(4);

    if added {
        container(content)
            .padding([2, 8])
            .width(Fill)
            .style(move |_| styles::diff_row(added_background()))
            .into()
    } else {
        container(content).padding([2, 8]).width(Fill).into()
    }
}

/// Editable inserted row (no diff gutter numbers yet).
fn editable_extra_row(
    tab_index: usize,
    anchor: usize,
    id: u32,
    content: &text_editor::Content,
) -> Element<'_, Message> {
    let key = RowKey::Extra { anchor, id };
    let content = row![
        text("    ".to_string()).size(11),
        text(" +++").size(11).color(styles::text_muted()),
        text("+")
            .size(12)
            .color(styles::status_color(crate::git::FileChangeKind::Added)),
        container(row_editor(tab_index, key, content)).width(Fill),
    ]
    .spacing(4)
    .align_y(iced::Alignment::Center);

    container(content)
        .padding([2, 8])
        .width(Fill)
        .style(move |_| styles::diff_row(added_background()))
        .into()
}

/// Read-only removed anchor row.
fn removed_anchor_row(line: &DiffLine) -> Element<'_, Message> {
    let content = row![
        text(gutter_no(line.old_lineno))
            .size(11)
            .color(styles::text_muted()),
        text("    ".to_string()).size(11),
        text("-")
            .size(12)
            .color(styles::status_color(crate::git::FileChangeKind::Deleted)),
        text(&line.content).size(12).color(styles::text_primary()),
    ]
    .spacing(4);
    container(content)
        .padding([2, 8])
        .width(Fill)
        .style(move |_| styles::diff_row(removed_background()))
        .into()
}

/// Read-only hunk header anchor row.
fn hunk_anchor_row(line: &DiffLine) -> Element<'_, Message> {
    let content = row![
        text("     ").size(11),
        text("     ").size(11),
        text("═")
            .size(12)
            .color(styles::status_color(crate::git::FileChangeKind::Renamed)),
        text(&line.content).size(12).color(styles::text_muted()),
    ]
    .spacing(4);
    container(content)
        .padding([2, 8])
        .width(Fill)
        .style(move |_| styles::diff_row(hunk_background()))
        .into()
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
    let mut bar = row![].spacing(3);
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
            container(row![select, close].spacing(1))
                .padding(0)
                .style(styles::row_card),
        );
    }
    scrollable(bar)
        .direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::new()
                .width(8)
                .margin(1)
                .scroller_width(6),
        ))
        .style(styles::scrollable_style)
        .into()
}

/// Icon-only toolbar: path, expand-all toggle, stage/unstage, discard, save.
#[allow(clippy::too_many_arguments)]
fn toolbar(
    tab: &DiffTab,
    tab_index: usize,
    staged: bool,
    unstaged: bool,
    discard_armed: bool,
    editable: bool,
    busy: bool,
    gap_count: usize,
    all_expanded: bool,
) -> Element<'_, Message> {
    let dirty = tab.is_dirty();
    let marker = text(if dirty { "●" } else { "○" })
        .size(12)
        .color(if dirty {
            styles::status_color(crate::git::FileChangeKind::Modified)
        } else {
            styles::text_muted()
        });
    let path_label = text(tab.path.to_string_lossy().into_owned())
        .size(13)
        .color(styles::text_primary());
    let mut actions = row![].spacing(2).align_y(iced::Alignment::Center);

    let expand_tip = if all_expanded {
        "Collapse all"
    } else {
        "Expand all"
    };
    let expand_msg = if all_expanded {
        Message::CollapseAllGaps(tab_index)
    } else {
        Message::ExpandAllGaps(tab_index)
    };
    let expand = button(text(EXPAND_ICON).size(14))
        .style(styles::icon_button)
        .on_press_maybe((!busy && gap_count > 0).then_some(expand_msg))
        .padding([4, 9]);
    actions = actions.push(with_tooltip(expand.into(), expand_tip));

    if unstaged {
        let stage = button(text(STAGE_ICON).size(14))
            .style(styles::icon_button)
            .on_press_maybe((!busy && !dirty).then_some(Message::StageTab(tab_index)))
            .padding([4, 9]);
        let tip = if dirty {
            "Save changes before staging"
        } else {
            "Stage"
        };
        actions = actions.push(with_tooltip(stage.into(), tip));
    }
    if staged {
        let unstage = button(text(UNSTAGE_ICON).size(14))
            .style(styles::icon_button)
            .on_press_maybe((!busy).then_some(Message::UnstageTab(tab_index)))
            .padding([4, 9]);
        actions = actions.push(with_tooltip(unstage.into(), "Unstage"));
    }

    let discard_tip = if discard_armed {
        "Click again to confirm discard"
    } else {
        "Discard changes"
    };
    let discard = button(
        text(if discard_armed {
            CONFIRM_ICON
        } else {
            DISCARD_ICON
        })
        .size(14),
    )
    .style(styles::danger_icon_button)
    .on_press_maybe((!busy).then_some(Message::DiscardTab(tab_index)))
    .padding([4, 9]);
    actions = actions.push(with_tooltip(discard.into(), discard_tip));

    let save = button(text(SAVE_ICON).size(14))
        .style(styles::primary_button)
        .on_press_maybe((!busy && dirty && editable).then_some(Message::SaveTab(tab_index)))
        .padding([4, 9]);
    let save_tip = if !editable {
        "Saving unavailable for this file"
    } else if dirty {
        "Save"
    } else {
        "No unsaved edits"
    };
    actions = actions.push(with_tooltip(save.into(), save_tip));

    row![marker, path_label, actions]
        .spacing(2)
        .align_y(iced::Alignment::Center)
        .into()
}

/// Small muted status line under the toolbar.
///
/// While dirty it also offers a text action that drops only the in-memory
/// inline edits; the workdir file on disk is left untouched.
fn status_line(
    tab: &DiffTab,
    tab_index: usize,
    editable: bool,
    busy: bool,
) -> Element<'_, Message> {
    let label = if tab.stale_model {
        "Diff outdated — save or discard to refresh.".to_string()
    } else if tab.is_dirty() {
        "Modified — unsaved.".to_string()
    } else if !tab.content_loaded {
        "Loading file...".to_string()
    } else if let Some(err) = &tab.content_error {
        err.clone()
    } else if !editable {
        if tab.diff_lines.is_empty() {
            "No textual diff for this file.".to_string()
        } else if is_truncated_diff(&tab.diff_lines) {
            "Diff too large — opened read-only to protect the file.".to_string()
        } else if is_binary_diff(&tab.diff_lines) {
            "Binary file — opened read-only.".to_string()
        } else {
            "Opened read-only.".to_string()
        }
    } else {
        format!("{} line(s).", tab.base_lines.len())
    };
    if tab.is_dirty() && !busy {
        let revert = button(text("Revert edits").size(12))
            .style(styles::soft_button)
            .on_press(Message::RevertTabEdits(tab_index))
            .padding([4, 10]);
        row![text(label).size(12).color(styles::text_muted()), revert,]
            .spacing(5)
            .align_y(iced::Alignment::Center)
            .into()
    } else {
        text(label).size(12).color(styles::text_muted()).into()
    }
}

/// Render the active tab as a full inline editor.
fn active_tab_view(
    tab: &DiffTab,
    tab_index: usize,
    staged: bool,
    unstaged: bool,
    discard_armed: bool,
    busy: bool,
) -> Element<'_, Message> {
    let editable = tab.can_edit_inline();
    let items = if tab.diff_loaded && tab.content_loaded && tab.content_error.is_none() {
        build_inline_items(tab)
    } else {
        Vec::new()
    };
    let gap_count = items
        .iter()
        .filter(|i| matches!(i, InlineItem::Gap { .. }))
        .count();
    // No collapsed gap remains when nothing is collapsible or every gap is
    // expanded; the toolbar then offers "Collapse all".
    let all_expanded = !items.iter().any(|i| matches!(i, InlineItem::Gap { .. }));

    let bar = toolbar(
        tab,
        tab_index,
        staged,
        unstaged,
        discard_armed,
        editable,
        busy,
        gap_count,
        all_expanded,
    );
    let mut content = column![bar, status_line(tab, tab_index, editable, busy)].spacing(3);

    if !tab.diff_loaded || !tab.content_loaded {
        content = content.push(text("Loading diff...").size(13).color(styles::text_muted()));
    } else if let Some(err) = &tab.content_error {
        content = content.push(
            text(format!("Cannot edit: {err}"))
                .size(13)
                .color(styles::text_muted()),
        );
        for line in &tab.diff_lines {
            content = content.push(diff_row(line));
        }
    } else if tab.diff_lines.is_empty() && tab.base_lines.is_empty() && !editable {
        content = content.push(
            text("No textual diff for this file.")
                .size(13)
                .color(styles::text_muted()),
        );
    } else {
        let mut lines = column![].spacing(1);
        for item in &items {
            match item {
                InlineItem::Hunk { anchor, pos } => {
                    if let Some(line) = tab.hunks_before.get(anchor).and_then(|v| v.get(*pos)) {
                        lines = lines.push(hunk_anchor_row(line));
                    }
                }
                InlineItem::Removed { anchor, pos } => {
                    if let Some(line) = tab.removed_before.get(anchor).and_then(|v| v.get(*pos)) {
                        lines = lines.push(removed_anchor_row(line));
                    }
                }
                InlineItem::File { base_idx } => {
                    lines = lines.push(editable_file_row(tab, tab_index, *base_idx));
                }
                InlineItem::Extra { anchor, id } => {
                    let key = RowKey::Extra {
                        anchor: *anchor,
                        id: *id,
                    };
                    if let Some(content) = tab.row_contents.get(&key) {
                        lines = lines.push(editable_extra_row(tab_index, *anchor, *id, content));
                    }
                }
                InlineItem::Gap { gap_index, hidden } => {
                    let (old_start, old_end, new_start, new_end) = inline_gap_range(tab, hidden);
                    lines = lines.push(gap_row(
                        hidden.len(),
                        old_start,
                        old_end,
                        new_start,
                        new_end,
                        Message::ToggleDiffGap(tab_index, *gap_index),
                    ));
                }
            }
        }
        content = content.push(
            scrollable(lines)
                .direction(scrollable::Direction::Vertical(
                    scrollable::Scrollbar::new()
                        .width(10)
                        .margin(1)
                        .scroller_width(6),
                ))
                .spacing(4)
                .style(styles::scrollable_style)
                .height(Fill),
        );
        if editable && !busy {
            let add = button(text(format!("{ADD_LINE_ICON} Add line")).size(12))
                .style(styles::soft_button)
                .on_press(Message::InlineAddLine(tab_index, tab.base_lines.len()))
                .padding([6, 12]);
            content = content.push(add);
        }
    }

    container(content)
        .padding(14)
        .width(Fill)
        .height(Fill)
        .style(styles::card)
        .into()
}

pub fn view<'a>(
    tabs: &'a [DiffTab],
    active: Option<usize>,
    files: &[FileStatus],
    busy: bool,
    pending_discard: Option<&Path>,
) -> Element<'a, Message> {
    let bar = tab_bar(tabs, active);
    let body: Element<'_, Message> = match active.and_then(|i| tabs.get(i)) {
        Some(tab) => {
            let index = active.unwrap_or(0);
            let entry = files.iter().find(|f| f.path == tab.path);
            let staged = entry.is_some_and(|f| f.staged);
            let unstaged = entry.is_some_and(|f| f.unstaged);
            let discard_armed = pending_discard.is_some_and(|p| p == tab.path);
            active_tab_view(tab, index, staged, unstaged, discard_armed, busy)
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

    container(column![bar, body].spacing(6))
        .width(Fill)
        .height(Fill)
        .into()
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
}
