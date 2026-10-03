//! Small widgets for the top commit panel:
//! title input, body editor and the split Commit button with its
//! expandable secondary-actions menu.

use crate::app::Message;
use crate::app::styles;
use crate::ui::drop_menu::DropMenu;
use iced::widget::{button, column, container, row, text, text_editor, text_input};
use iced::{Element, Fill};

/// Secondary action shown in the expandable menu under the Commit button.
///
/// Entries with a `redirect` render an extra `>` button on the right that
/// opens the related GUI instead of running the default action: the main
/// button stashes/pops immediately, while `>` opens the stash editor or the
/// stash list.
struct SecondaryAction {
    label: String,
    message: Message,
    redirect: Option<Message>,
    danger: bool,
}

/// Secondary actions available under the Commit split button.
fn secondary_actions(state: &crate::app::AppState) -> Vec<SecondaryAction> {
    let discard_label = if state.confirm_discard {
        "Click again to confirm discard"
    } else {
        "Discard all changes"
    };
    vec![
        SecondaryAction {
            label: "Stash changes".to_string(),
            message: Message::StashPressed,
            redirect: Some(Message::StashEditorOpened),
            danger: false,
        },
        SecondaryAction {
            label: "Pop stash".to_string(),
            message: Message::PopStashPressed,
            redirect: Some(Message::StashListOpened),
            danger: false,
        },
        SecondaryAction {
            label: discard_label.to_string(),
            message: Message::DiscardPressed,
            redirect: None,
            danger: true,
        },
    ]
}

/// Render the commit message panel (top of the left column).
pub fn view(state: &crate::app::AppState) -> Element<'_, Message> {
    let title_input = text_input("Commit title (required)...", &state.commit_title)
        .on_input(Message::CommitTitleChanged)
        .on_submit_maybe(state.can_commit().then_some(Message::CommitPressed))
        .style(styles::rounded_input)
        .padding(10);

    let body_editor = text_editor(&state.commit_body)
        .placeholder("Extended description (optional)...")
        .height(180)
        .style(styles::rounded_editor)
        .on_action(Message::CommitBodyEdited);

    let staged = state.staged_count();
    let commit_label = if staged > 0 {
        format!("Commit ({staged})")
    } else {
        "Commit".to_string()
    };
    let commit_button = button(text(commit_label).size(14))
        .on_press_maybe(state.can_commit().then_some(Message::CommitPressed))
        .style(styles::primary_split_main)
        .padding([9, 20])
        .width(Fill);

    let chevron = if state.commit_options_open {
        "\u{25B4}"
    } else {
        "\u{25BE}"
    };
    let menu_toggle = button(text(chevron).size(14))
        .on_press_maybe((!state.busy).then_some(Message::CommitOptionsToggled))
        .style(styles::primary_split_toggle)
        .padding([9, 14]);

    let split_button = row![commit_button, menu_toggle]
        .spacing(0)
        .align_y(iced::Alignment::Center)
        .width(Fill);

    // The menu floats above the widgets below instead of pushing them
    // aside: `DropMenu` reports only the split button size to the layout.
    // Extend `secondary_actions` to add new entries to the floating card.
    let mut dropdown = DropMenu::new(split_button, Message::CommitOptionsClosed);
    if state.commit_options_open {
        let mut items = column![].spacing(6);
        for action in secondary_actions(state) {
            let entry: Element<'_, Message> = match action.redirect {
                Some(redirect) => {
                    let main = button(text(action.label).size(13))
                        .on_press_maybe((!state.busy).then_some(action.message))
                        .style(styles::dropdown_split_main)
                        .padding([8, 12])
                        .width(Fill);
                    let open = button(text("›").size(14))
                        .on_press_maybe((!state.busy).then_some(redirect))
                        .style(styles::dropdown_split_toggle)
                        .padding([8, 12]);
                    row![main, open].spacing(0).width(Fill).into()
                }
                None => {
                    let style = if action.danger {
                        styles::dropdown_danger_item
                    } else {
                        styles::dropdown_item
                    };
                    button(text(action.label).size(13))
                        .on_press_maybe((!state.busy).then_some(action.message))
                        .style(style)
                        .padding([8, 12])
                        .width(Fill)
                        .into()
                }
            };
            items = items.push(entry);
        }
        let floating = container(items)
            .padding(10)
            .width(Fill)
            .style(styles::context_menu);
        dropdown = dropdown.menu(floating);
    }

    container(
        column![
            text("Commit message")
                .size(14)
                .color(styles::text_primary()),
            title_input,
            body_editor,
            Element::new(dropdown),
        ]
        .spacing(5),
    )
    .padding(14)
    .width(Fill)
    .style(styles::card)
    .into()
}
