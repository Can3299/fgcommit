//! Scrollable change list (bottom of the left column).

use crate::app::Message;
use crate::app::styles::{self, status_color};
use crate::git::FileStatus;
use iced::widget::text::Wrapping;
use iced::widget::{Space, button, column, container, row, text, tooltip};
use iced::{Element, Fill};
use std::path::Path;

/// Unicode glyphs for the per-file icon buttons (no extra font needed).
const STAGE_ICON: &str = "+";
const UNSTAGE_ICON: &str = "\u{2212}";
const DISCARD_ICON: &str = "\u{d7}";
const CONFIRM_ICON: &str = "?";
const REFRESH_ICON: &str = "\u{21bb}";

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

    let name = file.path.to_string_lossy().into_owned();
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
pub fn view<'a>(
    files: &'a [FileStatus],
    busy: bool,
    pending_discard: Option<&'a Path>,
) -> Element<'a, Message> {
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
        text(format!("Changes ({})", files.len()))
            .size(14)
            .color(styles::text_primary()),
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
