//! Scrollable change list (bottom of the left column).

use crate::app::Message;
use crate::app::styles::{self, status_color};
use crate::git::FileStatus;
use iced::widget::{button, column, container, row, text};
use iced::{Element, Fill};

/// Render one file row: status badge, clickable name, Stage/Unstage buttons.
fn file_row(index: usize, file: &FileStatus) -> Element<'_, Message> {
    let kind = file.kind;
    let badge = container(text(format!(" {} ", file.kind.code())).size(13))
        .padding([3, 2])
        .style(move |theme| styles::badge(theme, kind));

    let name = file.path.to_string_lossy().into_owned();
    let name_button = button(text(name).size(13))
        .style(button::text)
        .on_press(Message::FileClicked(index))
        .padding(4);

    let mut actions = row![].spacing(4);
    if file.unstaged {
        actions = actions.push(
            button(text("Stage").size(12))
                .style(styles::soft_button)
                .on_press(Message::StageFile(index))
                .padding([5, 10]),
        );
    }
    if file.staged {
        actions = actions.push(
            button(text("Unstage").size(12))
                .style(styles::soft_button)
                .on_press(Message::UnstageFile(index))
                .padding([5, 10]),
        );
    }

    let staged_marker = text(if file.staged { "●" } else { "○" })
        .size(12)
        .color(if file.staged {
            status_color(crate::git::FileChangeKind::Added)
        } else {
            styles::text_muted()
        });

    container(
        row![badge, staged_marker, name_button, actions]
            .spacing(8)
            .align_y(iced::Alignment::Center),
    )
    .padding([6, 8])
    .width(Fill)
    .style(styles::row_card)
    .into()
}

/// Render the whole change list with header buttons.
pub fn view(files: &[FileStatus], busy: bool) -> Element<'_, Message> {
    let refresh = button(text("Refresh").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!busy).then_some(Message::RefreshStatus))
        .padding([6, 12]);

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
        refresh,
        stage_all,
        unstage_all,
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    if files.is_empty() {
        let empty = column![
            header,
            container(
                text("No changes detected.")
                    .size(13)
                    .color(styles::text_muted())
            )
            .padding(14)
            .width(Fill)
            .style(styles::row_card),
        ]
        .spacing(10);
        return container(empty)
            .padding(14)
            .width(Fill)
            .style(styles::card)
            .into();
    }

    let mut list = column![].spacing(4);
    for (index, file) in files.iter().enumerate() {
        list = list.push(file_row(index, file));
    }

    // No internal scrollable: the whole left column scrolls as one page,
    // so Changes and History stay visible together while scrolling.
    let body = column![header, list].spacing(10);

    container(body)
        .padding(14)
        .width(Fill)
        .style(styles::card)
        .into()
}
