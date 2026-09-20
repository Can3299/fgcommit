//! Commit history list shown below the Changes panel.
//!
//! The list itself does not scroll internally; the whole left column scrolls
//! as one page. History is paginated (`Load more`) so huge repositories stay
//! responsive.

use crate::app::Message;
use crate::app::styles;
use crate::git::CommitSummary;
use iced::widget::{button, column, container, row, text};
use iced::{Element, Fill};
use std::time::{SystemTime, UNIX_EPOCH};

/// Human friendly relative time ("5m ago", "3h ago", "4d ago").
fn relative_time(timestamp_secs: i64) -> String {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(timestamp_secs);
    let delta = (now_secs - timestamp_secs).max(0);
    if delta < 60 {
        "just now".to_string()
    } else if delta < 3_600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3_600)
    } else if delta < 2_592_000 {
        format!("{}d ago", delta / 86_400)
    } else {
        format!("{}mo ago", delta / 2_592_000)
    }
}

/// One history row: short id badge + title + author/time. The whole row is a
/// button that opens the commit in the right pane.
fn history_row(commit: &CommitSummary, selected: bool) -> Element<'_, Message> {
    let oid = commit.id.clone();
    let badge = container(text(&commit.short_id).size(11))
        .padding([3, 6])
        .style(styles::accent_badge);

    let title = text(&commit.title).size(13).color(styles::text_primary());
    let meta = text(format!(
        "{} • {}",
        commit.author,
        relative_time(commit.timestamp)
    ))
    .size(11)
    .color(styles::text_muted());

    let content = row![badge, column![title, meta].spacing(2)]
        .spacing(8)
        .align_y(iced::Alignment::Center);

    let style = if selected {
        styles::tab_active
    } else {
        styles::soft_button
    };
    button(content)
        .style(style)
        .on_press(Message::HistoryCommitClicked(oid))
        .padding(8)
        .width(Fill)
        .into()
}

pub fn view(state: &crate::app::AppState) -> Element<'_, Message> {
    let refresh = button(text("Refresh").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!state.busy).then_some(Message::RefreshHistory))
        .padding([6, 12]);

    let header = row![
        text(format!("History ({})", state.history.len()))
            .size(14)
            .color(styles::text_primary()),
        refresh,
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    let selected_oid: Option<&str> = state
        .selected_commit
        .as_ref()
        .map(|selected| selected.oid());

    let mut body = column![header].spacing(10);

    if state.history.is_empty() {
        body = body.push(
            container(text("No commits yet.").size(13).color(styles::text_muted()))
                .padding(14)
                .width(Fill)
                .style(styles::row_card),
        );
    } else {
        let mut list = column![].spacing(4);
        for commit in state.history.iter() {
            let is_selected = selected_oid == Some(commit.id.as_str());
            list = list.push(history_row(commit, is_selected));
        }
        body = body.push(list);

        let load_more = button(text("Load more").size(13))
            .style(styles::soft_button)
            .on_press_maybe((!state.busy).then_some(Message::LoadMoreHistory))
            .padding([6, 12]);
        body = body.push(load_more);
    }

    container(body)
        .padding(14)
        .width(Fill)
        .style(styles::card)
        .into()
}
