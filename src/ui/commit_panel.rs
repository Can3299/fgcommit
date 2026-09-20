//! Small widgets for the top commit panel:
//! title input, body editor, Commit / Discard buttons.

use crate::app::Message;
use crate::app::styles;
use iced::widget::{button, column, container, row, text, text_editor, text_input};
use iced::{Element, Fill};

/// Render the commit message panel (top of the left column).
pub fn view(state: &crate::app::AppState) -> Element<'_, Message> {
    let title_input = text_input("Commit title (required)...", &state.commit_title)
        .on_input(Message::CommitTitleChanged)
        .on_submit_maybe(state.can_commit().then_some(Message::CommitPressed))
        .padding(8);

    let body_editor = text_editor(&state.commit_body)
        .placeholder("Extended description (optional)...")
        .height(110)
        .on_action(Message::CommitBodyEdited);

    let commit_button = button(text("Commit").size(14))
        .on_press_maybe(state.can_commit().then_some(Message::CommitPressed))
        .padding([8, 18]);

    let discard_label = if state.confirm_discard {
        "Confirm discard?"
    } else {
        "Discard all"
    };
    let discard_button = button(text(discard_label).size(14))
        .on_press_maybe((!state.busy).then_some(Message::DiscardPressed))
        .style(styles::danger_button)
        .padding([8, 14]);

    let staged_hint = text(format!(
        "{} staged • {} unstaged",
        state.staged_count(),
        state.unstaged_count()
    ))
    .size(12);

    let buttons = row![commit_button, discard_button, staged_hint]
        .spacing(10)
        .align_y(iced::Alignment::Center);

    container(
        column![
            text("Commit message").size(14),
            title_input,
            body_editor,
            buttons,
        ]
        .spacing(8),
    )
    .padding(10)
    .width(Fill)
    .into()
}
