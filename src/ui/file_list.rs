//! Scrollable change list (bottom of the left column).

use crate::app::Message;
use crate::app::state::AppState;
use crate::app::styles::{self, status_color};
use crate::git::FileStatus;
use iced::widget::text::Wrapping;
use iced::widget::{MouseArea, Space, button, column, container, row, text, tooltip};
use iced::{Element, Fill};
use std::path::Path;

/// Unicode glyphs for the per-file icon buttons (no extra font needed).
const STAGE_ICON: &str = "+";
const UNSTAGE_ICON: &str = "\u{2212}";
const DISCARD_ICON: &str = "\u{d7}";
const CONFIRM_ICON: &str = "?";
const REFRESH_ICON: &str = "\u{21bb}";
/// Label of the Changes info button opening the statistics summary.
const INFO_ICON: &str = "i";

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

/// One labeled statistics row inside the info tooltip.
fn stat_row(label: &str, value: String, color: iced::Color) -> Element<'_, Message> {
    row![
        text(label).size(12).color(styles::text_muted()),
        Space::new().width(Fill),
        text(value).size(12).color(color),
    ]
    .spacing(12)
    .width(Fill)
    .into()
}

/// Summary card shown when hovering the Changes info button.
///
/// Only reads cached state: the expensive counting runs in a background task
/// triggered by hovering, so rendering this card is always cheap.
fn stats_card(state: &AppState) -> Element<'_, Message> {
    let primary = styles::text_primary();
    let body: Element<'_, Message> = match (
        state.changes_stats.as_ref(),
        state.changes_stats_loading,
        state.changes_stats_error.as_deref(),
    ) {
        (Some(stats), _, _) => {
            let mut lines = column![
                stat_row("Changed files", stats.files_changed.to_string(), primary,),
                stat_row(
                    "Added lines",
                    format!("+{}", stats.added_lines),
                    status_color(crate::git::FileChangeKind::Added),
                ),
                stat_row(
                    "Removed lines",
                    format!("-{}", stats.removed_lines),
                    status_color(crate::git::FileChangeKind::Deleted),
                ),
                stat_row("Staged files", stats.staged_files.to_string(), primary),
                stat_row("Unstaged files", stats.unstaged_files.to_string(), primary),
            ]
            .spacing(2);
            if stats.truncated {
                lines = lines.push(
                    text("Counts capped for large files.")
                        .size(11)
                        .color(styles::text_muted()),
                );
            }
            lines.into()
        }
        (None, true, _) => text("Calculating…")
            .size(12)
            .color(styles::text_muted())
            .into(),
        (None, false, Some(err)) => column![
            text("Failed to load statistics.")
                .size(12)
                .color(styles::text_primary()),
            text(err.to_string()).size(11).color(styles::text_muted()),
        ]
        .spacing(2)
        .into(),
        (None, false, None) => text("Hover to calculate change statistics.")
            .size(12)
            .color(styles::text_muted())
            .into(),
    };
    // Fixed compact width: without it the `Fill` spacer in each row stretches
    // the card across the whole pane.
    container(body)
        .padding(8)
        .width(220.0)
        .style(styles::tooltip_bubble)
        .into()
}

/// Info button next to the Changes title with the statistics hover card.
///
/// Hovering triggers a background computation (`ChangesStatsHovered`); the
/// card itself only renders the cached result.
fn info_button(state: &AppState) -> Element<'_, Message> {
    // Clicking re-triggers the computation, so the summary can be refreshed
    // without leaving and re-entering the hover area.
    let hovered: Element<'_, Message> = MouseArea::new(
        button(text(INFO_ICON).size(12))
            .style(styles::icon_button)
            .on_press(Message::ChangesStatsHovered)
            .padding([4, 10]),
    )
    .on_enter(Message::ChangesStatsHovered)
    .into();
    tooltip(hovered, stats_card(state), tooltip::Position::Bottom).into()
}

/// Display label for a file, showing both sides of a rename.
fn path_label(file: &FileStatus) -> String {
    match file.old_path() {
        Some(old) => format!("{} → {}", old.display(), file.path.display()),
        None => file.path.to_string_lossy().into_owned(),
    }
}

/// Render one file row: status badge, clickable name, icon actions.
fn file_row(
    index: usize,
    file: &FileStatus,
    busy: bool,
    discard_armed: bool,
) -> Element<'_, Message> {
    let kind = file.kind;
    let badge = container(text(format!(" {} ", file.kind.code())).size(13))
        .padding([3, 2])
        .style(move |theme| styles::badge(theme, kind));

    let name = path_label(file);
    // The name cell takes all remaining width and clips long paths on a
    // single line, so the icon actions stay pinned to the right edge and
    // are never squeezed or overlapped.
    let name_button = button(text(name).size(13).wrapping(Wrapping::None))
        .style(button::text)
        .on_press(Message::FileClicked(index))
        .padding(4)
        .width(Fill);
    let name_cell = container(name_button).width(Fill).clip(true);

    let mut actions = row![].spacing(2);
    if file.unstaged {
        let stage = button(text(STAGE_ICON).size(14))
            .style(styles::icon_button)
            .on_press_maybe((!busy).then_some(Message::StageFile(index)))
            .padding([4, 9]);
        actions = actions.push(with_tooltip(stage.into(), "Stage"));
    }
    if file.staged {
        let unstage = button(text(UNSTAGE_ICON).size(14))
            .style(styles::icon_button)
            .on_press_maybe((!busy).then_some(Message::UnstageFile(index)))
            .padding([4, 9]);
        actions = actions.push(with_tooltip(unstage.into(), "Unstage"));
    }
    let discard_tip = if discard_armed {
        "Click again to confirm discard"
    } else {
        "Discard changes"
    };
    let discard_label = if discard_armed {
        CONFIRM_ICON
    } else {
        DISCARD_ICON
    };
    let discard = button(text(discard_label).size(14))
        .style(styles::danger_icon_button)
        .on_press_maybe((!busy).then_some(Message::DiscardFile(index)))
        .padding([4, 9]);
    actions = actions.push(with_tooltip(discard.into(), discard_tip));

    let staged_marker = text(if file.staged { "●" } else { "○" })
        .size(12)
        .color(if file.staged {
            status_color(crate::git::FileChangeKind::Added)
        } else {
            styles::text_muted()
        });

    container(
        row![badge, staged_marker, name_cell, actions]
            .spacing(4)
            .width(Fill)
            .align_y(iced::Alignment::Center),
    )
    .padding([6, 8])
    .width(Fill)
    .style(styles::row_card)
    .into()
}

/// Render the whole change list with header buttons.
pub fn view(state: &AppState) -> Element<'_, Message> {
    let files = &state.files;
    let busy = state.busy;
    let pending_discard: Option<&Path> = state.pending_discard.as_deref();

    let refresh = button(text(REFRESH_ICON).size(14))
        .style(styles::icon_button)
        .on_press_maybe((!busy).then_some(Message::RefreshStatus))
        .padding([4, 9]);
    let refresh = with_tooltip(refresh.into(), "Refresh status");

    let stage_all = button(text("Stage all").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!busy && !files.is_empty()).then_some(Message::StageAll))
        .padding([6, 12]);

    let unstage_all = button(text("Unstage all").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!busy && !files.is_empty()).then_some(Message::UnstageAll))
        .padding([6, 12]);

    let header = row![
        text("Changes").size(14).color(styles::text_primary()),
        info_button(state),
        Space::new().width(Fill),
        stage_all,
        unstage_all,
        refresh,
    ]
    .spacing(4)
    .align_y(iced::Alignment::Center)
    .width(Fill);

    if files.is_empty() {
        let empty = column![
            header,
            container(
                text("No changes detected.")
                    .size(13)
                    .color(styles::text_muted())
            )
            .padding(12)
            .width(Fill)
            .style(styles::row_card),
        ]
        .spacing(4);
        return container(empty)
            .padding(12)
            .width(Fill)
            .style(styles::card)
            .into();
    }

    let mut list = column![].spacing(2);
    for (index, file) in files.iter().enumerate() {
        let discard_armed = match pending_discard {
            Some(pending) => pending == file.path,
            None => false,
        };
        list = list.push(file_row(index, file, busy, discard_armed));
    }

    // No internal scrollable: the whole left column scrolls as one page,
    // so Changes and History stay visible together while scrolling.
    let body = column![header, list].spacing(4);

    container(body)
        .padding(12)
        .width(Fill)
        .style(styles::card)
        .into()
}
