//! Right-pane historic commit view.
//!
//! Layout mirrors the request: title on top, description below it, changed
//! files at the bottom in the same style as the Changes list. Clicking a
//! changed file opens its diff inline using the shared diff renderer.

use crate::app::Message;
use crate::app::state::HistoricCommitView;
use crate::app::styles;
use crate::ui::diff_viewer::{DiffViewItem, collapse_diff_lines, diff_row, gap_row};
use iced::widget::{button, column, container, row, scrollable, text};
use iced::{Element, Fill};

/// Display label for a file, showing both sides of a rename.
fn path_label(path: &std::path::Path, old_path: Option<&std::path::Path>) -> String {
    match old_path {
        Some(old) => format!("{} → {}", old.display(), path.display()),
        None => path.to_string_lossy().into_owned(),
    }
}

/// One changed-file row in the same style as the Changes list.
fn historic_file_row(file: &crate::git::HistoricFile, open: bool) -> Element<'_, Message> {
    let kind = file.kind;
    let badge = container(text(format!(" {} ", file.kind.code())).size(13))
        .padding([3, 2])
        .style(move |theme| styles::badge(theme, kind));

    let path = file.path.clone();
    let old_path = file.old_path.clone();
    let name = path_label(&file.path, file.old_path.as_deref());
    let name_button = button(text(name).size(13))
        .style(if open {
            styles::tab_active
        } else {
            button::text
        })
        .on_press(Message::HistoryFileClicked(path, old_path))
        .padding(4);

    container(
        row![badge, name_button]
            .spacing(4)
            .align_y(iced::Alignment::Center),
    )
    .padding([6, 8])
    .width(Fill)
    .style(styles::row_card)
    .into()
}

pub fn view(selected: &HistoricCommitView, _busy: bool) -> Element<'_, Message> {
    let summary = &selected.details.summary;

    let back = button(text("← Back to changes").size(12))
        .style(styles::soft_button)
        .on_press(Message::BackToWorkingCopy)
        .padding([6, 12]);

    let id_badge = container(text(&summary.short_id).size(11))
        .padding([3, 6])
        .style(styles::accent_badge);

    let title = text(&summary.title).size(18).color(styles::text_primary());

    let meta = text(format!("{} • {}", summary.author, summary.id))
        .size(11)
        .color(styles::text_muted());

    let mut content = column![row![back].spacing(0), id_badge, title, meta,].spacing(4);

    if !summary.body.is_empty() {
        content = content.push(
            container(text(&summary.body).size(13).color(styles::text_primary()))
                .padding(10)
                .width(Fill)
                .style(styles::row_card),
        );
    }

    let files_header = text(format!("Changed files ({})", selected.details.files.len()))
        .size(14)
        .color(styles::text_primary());
    content = content.push(files_header);

    if selected.details.files.is_empty() {
        content = content.push(
            text("No files changed in this commit.")
                .size(13)
                .color(styles::text_muted()),
        );
    } else {
        let mut list = column![].spacing(2);
        for file in selected.details.files.iter() {
            let is_open = selected.open_file.as_ref() == Some(&file.path);
            list = list.push(historic_file_row(file, is_open));
        }
        content = content.push(list);
    }

    // Open file diff, rendered with the shared diff row renderer.
    if let Some(open_path) = &selected.open_file {
        let old_path = selected
            .details
            .files
            .iter()
            .find(|file| &file.path == open_path)
            .and_then(|file| file.old_path.as_deref());
        let diff_header = text(format!("Diff — {}", path_label(open_path, old_path)))
            .size(14)
            .color(styles::text_primary());
        content = content.push(diff_header);

        if selected.loading_diff {
            content = content.push(text("Loading diff...").size(13).color(styles::text_muted()));
        } else {
            match selected.file_diffs.get(open_path) {
                Some(lines) if !lines.is_empty() => {
                    let mut diff_lines = column![].spacing(1);
                    let empty_gaps = std::collections::HashSet::new();
                    let expanded = selected.expanded_gaps.get(open_path).unwrap_or(&empty_gaps);
                    for item in collapse_diff_lines(lines, expanded) {
                        match item {
                            DiffViewItem::Line(line) => {
                                diff_lines = diff_lines.push(diff_row(line));
                            }
                            DiffViewItem::Gap {
                                gap_index,
                                hidden_count,
                                old_start,
                                old_end,
                                new_start,
                                new_end,
                            } => {
                                diff_lines = diff_lines.push(gap_row(
                                    hidden_count,
                                    old_start,
                                    old_end,
                                    new_start,
                                    new_end,
                                    Message::ToggleHistoryDiffGap(open_path.clone(), gap_index),
                                ));
                            }
                        }
                    }
                    content = content.push(diff_lines);
                }
                _ => {
                    content = content.push(
                        text("No textual diff for this file.")
                            .size(13)
                            .color(styles::text_muted()),
                    );
                }
            }
        }
    }

    container(
        scrollable(content.spacing(5))
            .direction(scrollable::Direction::Vertical(
                scrollable::Scrollbar::new()
                    .width(10)
                    .margin(1)
                    .scroller_width(6),
            ))
            .spacing(4)
            .style(styles::scrollable_style)
            .height(Fill),
    )
    .padding(14)
    .width(Fill)
    .height(Fill)
    .style(styles::card)
    .into()
}
