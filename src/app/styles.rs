//! Shared color constants and small style helpers.

use iced::widget::{button, container};
use iced::{Background, Border, Color, Theme};

/// Status badge colors (text on transparent badge).
pub fn status_color(kind: crate::git::FileChangeKind) -> Color {
    match kind {
        crate::git::FileChangeKind::Modified => Color::from_rgb(0.95, 0.75, 0.20),
        crate::git::FileChangeKind::Added => Color::from_rgb(0.30, 0.85, 0.45),
        crate::git::FileChangeKind::Deleted => Color::from_rgb(0.95, 0.35, 0.35),
        crate::git::FileChangeKind::Renamed => Color::from_rgb(0.35, 0.65, 0.95),
        crate::git::FileChangeKind::TypeChanged => Color::from_rgb(0.75, 0.55, 0.95),
        crate::git::FileChangeKind::Untracked => Color::from_rgb(0.55, 0.80, 0.55),
    }
}

/// Background for an added diff line.
pub fn added_background() -> Background {
    Background::Color(Color::from_rgba(0.16, 0.45, 0.25, 0.45))
}

/// Background for a removed diff line.
pub fn removed_background() -> Background {
    Background::Color(Color::from_rgba(0.55, 0.20, 0.20, 0.45))
}

/// Background for a hunk header line.
pub fn hunk_background() -> Background {
    Background::Color(Color::from_rgba(0.25, 0.35, 0.55, 0.40))
}

/// Style for the red error banner container.
pub fn error_banner(theme: &Theme) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(Background::Color(Color::from_rgba(0.55, 0.16, 0.16, 0.90)));
    style.border = Border {
        color: Color::from_rgb(0.85, 0.30, 0.30),
        width: 1.0,
        radius: 6.0.into(),
    };
    style.text_color = Some(Color::WHITE);
    style
}

/// Style for the green info banner container.
pub fn info_banner(theme: &Theme) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(Background::Color(Color::from_rgba(0.14, 0.40, 0.22, 0.90)));
    style.border = Border {
        color: Color::from_rgb(0.30, 0.70, 0.40),
        width: 1.0,
        radius: 6.0.into(),
    };
    style.text_color = Some(Color::WHITE);
    style
}

/// Danger (red) button style for Discard.
pub fn danger_button(theme: &Theme, status: button::Status) -> button::Style {
    match status {
        button::Status::Hovered | button::Status::Pressed => button::Style {
            background: Some(Background::Color(Color::from_rgb(0.65, 0.20, 0.20))),
            text_color: Color::WHITE,
            border: Border {
                radius: 6.0.into(),
                ..Default::default()
            },
            ..button::danger(theme, status)
        },
        _ => button::danger(theme, status),
    }
}
