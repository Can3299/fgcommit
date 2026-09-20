//! Scrollable change list (bottom of the left column).

use crate::app::Message;
use crate::app::styles::status_color;
use crate::git::FileStatus;
use iced::widget::{button, column, container, row, scrollable, text};
use iced::{Element, Fill};

/// Render one file row: status badge, clickable name, Stage/Unstage buttons.
fn file_row(index: usize, file: &FileStatus) -> Element<'_, Message> {
    let badge = text(format!(" {} ", file.kind.code()))
        .size(13)
        .color(status_color(file.kind));

    let name = file.path.to_string_lossy().into_owned();
    let name_button = button(text(name).size(13))
        .style(button::text)
        .on_press(Message::FileClicked(index))
        .padding(4);

    let mut actions = row![].spacing(4);
    if file.unstaged {
        actions = actions.push(
            button(text("Stage").size(12))
                .on_press(Message::StageFile(index))
                .padding([4, 8]),
        );
    }
    if file.staged {
        actions = actions.push(
            button(text("Unstage").size(12))
                .on_press(Message::UnstageFile(index))
                .padding([4, 8]),
        );
    }

    let staged_marker = text(if file.staged { "●" } else { "○" }).size(12);

    container(
        row![badge, staged_marker, name_button, actions]
            .spacing(6)
            .align_y(iced::Alignment::Center),
    )
    .padding([2, 4])
    .width(Fill)
    .into()
}

/// Render the whole change list with header buttons.
pub fn view(files: &[FileStatus], busy: bool) -> Element<'_, Message> {
    let refresh = button(text("Refresh").size(13))
        .on_press_maybe((!busy).then_some(Message::RefreshStatus))
        .padding([5, 12]);

    let stage_all = button(text("Stage all").size(13))
        .on_press_maybe((!busy && !files.is_empty()).then_some(Message::StageAll))
        .padding([5, 12]);

    let unstage_all = button(text("Unstage all").size(13))
        .on_press_maybe((!busy && !files.is_empty()).then_some(Message::UnstageAll))
        .padding([5, 12]);

    let header = row![
        text(format!("Changes ({})", files.len())).size(14),
        refresh,
        stage_all,
        unstage_all,
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    if files.is_empty() {
        let empty = column![
            header,
            container(text("No changes detected.").size(13))
                .padding(12)
                .width(Fill),
        ]
        .spacing(8);
        return container(empty).padding(10).width(Fill).into();
    }

    let mut list = column![].spacing(2);
    for (index, file) in files.iter().enumerate() {
        list = list.push(file_row(index, file));
    }

    let body = column![header, scrollable(list).height(Fill).spacing(2),].spacing(8);

    container(body).padding(10).width(Fill).height(Fill).into()
}
