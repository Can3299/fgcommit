//! Commit history list shown below the Changes panel.
//!
//! The list itself does not scroll internally; the whole left column scrolls
//! as one page. History is paginated (`Load more`) so huge repositories stay
//! responsive.

use crate::app::Message;
use crate::app::styles;
use crate::git::CommitSummary;
use iced::widget::{MouseArea, Space, button, column, container, row, text, tooltip};
use iced::{Element, Fill};
use std::time::{SystemTime, UNIX_EPOCH};

/// Refresh glyph shared with the Changes panel (no extra font needed).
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

/// One history row: short id badge + title + author/time. Left click opens
/// the commit in the right pane; right click opens the context menu.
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

    let content = row![badge, column![title, meta].spacing(1)]
        .spacing(4)
        .align_y(iced::Alignment::Center);

    let style = if selected {
        styles::tab_active
    } else {
        styles::soft_button
    };
    let row_button = button(content)
        .style(style)
        .on_press(Message::HistoryCommitClicked(oid.clone()))
        .padding(8)
        .width(Fill);
    MouseArea::new(row_button)
        .on_right_press(Message::HistoryContextMenuOpened(oid))
        .on_move(Message::CursorMoved)
        .into()
}

pub fn view(state: &crate::app::AppState) -> Element<'_, Message> {
    let refresh = button(text(REFRESH_ICON).size(14))
        .style(styles::icon_button)
        .on_press_maybe((!state.busy).then_some(Message::RefreshHistory))
        .padding([4, 9]);
    let refresh = with_tooltip(refresh.into(), "Refresh history");

    let header = row![
        text(format!("History ({})", state.history.len()))
            .size(14)
            .color(styles::text_primary()),
        Space::new().width(Fill),
        refresh,
    ]
    .spacing(4)
    .align_y(iced::Alignment::Center)
    .width(Fill);

    let selected_oid: Option<&str> = state.active_history_oid();

    let mut body = column![header].spacing(4);

    if state.history.is_empty() {
        body = body.push(
            container(text("No commits yet.").size(13).color(styles::text_muted()))
                .padding(12)
                .width(Fill)
                .style(styles::row_card),
        );
    } else {
        let mut list = column![].spacing(2);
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
        .padding(12)
        .width(Fill)
        .style(styles::card)
        .into()
}
