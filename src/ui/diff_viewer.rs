//! Right-hand tabbed diff viewer with a per-file editor.
//!
//! Each tab streams its diff as colored rows (lazy inside a `scrollable`)
//! and can reveal an editable `text_editor` so file contents can be changed
//! without leaving the app.

use crate::app::Message;
use crate::app::state::DiffTab;
use crate::app::styles::{added_background, hunk_background, removed_background};
use crate::git::{DiffLine, DiffLineKind};
use iced::widget::{button, column, container, row, scrollable, text, text_editor};
use iced::{Background, Element, Fill};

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

/// Render a single diff line as `old | new | sign | content`.
fn diff_row(line: &DiffLine) -> Element<'_, Message> {
    let tone = tone_of(line.kind);
    let old = line
        .old_lineno
        .map_or("    ".to_string(), |n| format!("{n:>4}"));
    let new = line
        .new_lineno
        .map_or("    ".to_string(), |n| format!("{n:>4}"));

    let content = row![
        text(old).size(11),
        text(new).size(11),
        text(sign_of(line.kind)).size(12),
        text(&line.content).size(12),
    ]
    .spacing(8);

    match background_of(&tone) {
        Some(background) => container(content)
            .padding([1, 6])
            .width(Fill)
            .style(move |_| iced::widget::container::Style {
                background: Some(background),
                ..Default::default()
            })
            .into(),
        None => container(content).padding([1, 6]).width(Fill).into(),
    }
}

/// Render the tab bar (closable tabs).
fn tab_bar(tabs: &[DiffTab], active: Option<usize>) -> Element<'_, Message> {
    if tabs.is_empty() {
        return container(text("No file selected. Click a file on the left.").size(13))
            .padding(10)
            .into();
    }
    let mut bar = row![].spacing(4);
    for (index, tab) in tabs.iter().enumerate() {
        let is_active = Some(index) == active;
        let label = if is_active {
            format!("● {}", tab.title())
        } else {
            tab.title()
        };
        let select = button(text(label).size(12))
            .on_press(Message::TabSelected(index))
            .padding([5, 10]);
        let close = button(text("×").size(13))
            .on_press(Message::TabClosed(index))
            .padding([5, 8]);
        bar = bar.push(row![select, close].spacing(2));
    }
    scrollable(bar)
        .direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::default(),
        ))
        .into()
}

/// Render the active tab: diff lines + collapsible file editor.
fn active_tab_view(tab: &DiffTab, tab_index: usize, busy: bool) -> Element<'_, Message> {
    let path_label = text(tab.path.to_string_lossy().into_owned()).size(13);

    let toggle_label = if tab.editor_visible {
        "Hide editor"
    } else {
        "Edit file"
    };
    let toggle = button(text(toggle_label).size(12))
        .on_press(Message::ToggleEditor(tab_index))
        .padding([5, 10]);

    let mut content = column![row![path_label, toggle].spacing(10)].spacing(8);

    if !tab.diff_loaded {
        content = content.push(text("Loading diff...").size(13));
    } else if tab.diff_lines.is_empty() {
        content = content.push(text("No textual diff for this file.").size(13));
    } else {
        let mut lines = column![].spacing(0);
        // Bounded by MAX_DIFF_LINES at load time; scrollable keeps rendering lazy.
        for line in tab.diff_lines.iter() {
            lines = lines.push(diff_row(line));
        }
        content = content.push(scrollable(lines).height(Fill).spacing(0));
    }

    if tab.editor_visible {
        let editor = if tab.content_loaded {
            text_editor(&tab.editor)
                .height(220)
                .on_action(move |action| Message::FileEditorEdited(tab_index, action))
        } else {
            text_editor(&tab.editor).height(220)
        };
        let dirty = text(if tab.editor_dirty {
            "Modified — unsaved"
        } else {
            "No unsaved edits"
        })
        .size(12);
        let save = button(text("Save file").size(12))
            .on_press_maybe((!busy && tab.editor_dirty).then_some(Message::SaveFile(tab_index)))
            .padding([6, 14]);
        content = content.push(column![row![dirty, save].spacing(10), editor].spacing(6));
    }

    container(content)
        .padding(10)
        .width(Fill)
        .height(Fill)
        .into()
}

pub fn view(tabs: &[DiffTab], active: Option<usize>, busy: bool) -> Element<'_, Message> {
    let bar = tab_bar(tabs, active);
    let body: Element<'_, Message> = match active.and_then(|i| tabs.get(i)) {
        Some(tab) => {
            let index = active.unwrap_or(0);
            active_tab_view(tab, index, busy)
        }
        None => container(text("Select a file to preview its diff.").size(13))
            .padding(12)
            .width(Fill)
            .into(),
    };

    container(column![bar, body].spacing(8))
        .padding(6)
        .width(Fill)
        .height(Fill)
        .into()
}
