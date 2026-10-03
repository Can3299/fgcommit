//! Modern dark styling: rounded cards, soft buttons, tinted badges.
//!
//! All colors are tuned for a near-black theme (`Theme::Dark`): slightly
//! lifted surfaces, 1px soft borders, generous corner radii and an indigo
//! accent. Widget styles are derived from the theme defaults and only
//! override what is needed, so they keep working across theme tweaks.

use iced::widget::scrollable as iced_scrollable;
use iced::widget::{button, container, text_editor, text_input};
use iced::{Background, Border, Color, Theme};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Card / panel surface on near-black backgrounds.
pub fn surface() -> Color {
    Color::from_rgb(0.105, 0.105, 0.135)
}

/// Slightly lifted surface for rows, tabs and hover states.
pub fn surface_raised() -> Color {
    Color::from_rgb(0.145, 0.145, 0.185)
}

/// Soft 1px border used by cards and inputs.
pub fn border_color() -> Color {
    Color::from_rgb(0.245, 0.245, 0.305)
}

/// Primary indigo accent.
pub fn accent() -> Color {
    Color::from_rgb(0.45, 0.50, 0.96)
}

/// Accent on hover.
pub fn accent_hover() -> Color {
    Color::from_rgb(0.55, 0.60, 1.0)
}

/// Accent while pressed.
pub fn accent_pressed() -> Color {
    Color::from_rgb(0.35, 0.39, 0.84)
}

/// Primary text on dark surfaces.
pub fn text_primary() -> Color {
    Color::from_rgb(0.93, 0.93, 0.96)
}

/// Dimmed secondary text.
pub fn text_muted() -> Color {
    Color::from_rgb(0.60, 0.62, 0.70)
}

/// Status badge text colors (bright enough for dark backgrounds).
pub fn status_color(kind: crate::git::FileChangeKind) -> Color {
    match kind {
        crate::git::FileChangeKind::Modified => Color::from_rgb(1.0, 0.80, 0.30),
        crate::git::FileChangeKind::Added => Color::from_rgb(0.35, 0.90, 0.50),
        crate::git::FileChangeKind::Deleted => Color::from_rgb(1.0, 0.42, 0.42),
        crate::git::FileChangeKind::Renamed => Color::from_rgb(0.42, 0.70, 1.0),
        crate::git::FileChangeKind::TypeChanged => Color::from_rgb(0.78, 0.60, 1.0),
        crate::git::FileChangeKind::Untracked => Color::from_rgb(0.60, 0.85, 0.60),
    }
}

/// Soft tinted background behind a status badge (same hue, low alpha).
pub fn status_tint(kind: crate::git::FileChangeKind) -> Background {
    let tint = match kind {
        crate::git::FileChangeKind::Modified => Color::from_rgba(1.0, 0.80, 0.30, 0.14),
        crate::git::FileChangeKind::Added => Color::from_rgba(0.35, 0.90, 0.50, 0.14),
        crate::git::FileChangeKind::Deleted => Color::from_rgba(1.0, 0.42, 0.42, 0.14),
        crate::git::FileChangeKind::Renamed => Color::from_rgba(0.42, 0.70, 1.0, 0.14),
        crate::git::FileChangeKind::TypeChanged => Color::from_rgba(0.78, 0.60, 1.0, 0.16),
        crate::git::FileChangeKind::Untracked => Color::from_rgba(0.60, 0.85, 0.60, 0.14),
    };
    Background::Color(tint)
}

// ---------------------------------------------------------------------------
// Containers
// ---------------------------------------------------------------------------

fn rounded_border(radius: f32) -> Border {
    Border {
        color: border_color(),
        width: 1.0,
        radius: radius.into(),
    }
}

/// Large rounded card used for panels (commit box, file list, diff view).
pub fn card(theme: &Theme) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(Background::Color(surface()));
    style.border = rounded_border(12.0);
    style.text_color = Some(text_primary());
    style
}

/// Subtle dark scrollbars shared by every scrollable pane.
///
/// Transparent rails with a soft thumb keep the scrollbar visible without
/// stealing visual weight, and the thumb brightens on hover/drag for
/// feedback. Used together with an embedded scrollbar
/// (`Scrollbar::spacing`) so the bar takes layout space instead of floating
/// over card corners.
pub fn scrollable_style(theme: &Theme, status: iced_scrollable::Status) -> iced_scrollable::Style {
    let mut base = iced_scrollable::default(theme, status);
    let hovered_or_dragged = match status {
        iced_scrollable::Status::Active { .. } => false,
        iced_scrollable::Status::Hovered { .. } | iced_scrollable::Status::Dragged { .. } => true,
    };
    let thumb: Color = if hovered_or_dragged {
        Color::from_rgba(1.0, 1.0, 1.0, 0.28)
    } else {
        Color::from_rgba(1.0, 1.0, 1.0, 0.16)
    };
    let rail = iced_scrollable::Rail {
        background: Some(Background::Color(Color::from_rgba(1.0, 1.0, 1.0, 0.04))),
        border: Border {
            radius: 5.0.into(),
            ..Default::default()
        },
        scroller: iced_scrollable::Scroller {
            background: Background::Color(thumb),
            border: Border {
                radius: 5.0.into(),
                ..Default::default()
            },
        },
    };
    base.vertical_rail = rail;
    base.horizontal_rail = rail;
    base
}

/// Subtle row background for file entries.
pub fn row_card(theme: &Theme) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(Background::Color(Color::from_rgba(1.0, 1.0, 1.0, 0.025)));
    style.border = Border {
        color: Color::from_rgba(1.0, 1.0, 1.0, 0.05),
        width: 1.0,
        radius: 8.0.into(),
    };
    style.text_color = Some(text_primary());
    style
}

/// Pill badge behind a status letter.
pub fn badge(theme: &Theme, kind: crate::git::FileChangeKind) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(status_tint(kind));
    style.border = Border {
        color: status_color(kind),
        width: 1.0,
        radius: 10.0.into(),
    };
    style.text_color = Some(status_color(kind));
    style
}

/// Accent badge for commit short ids in the history list.
pub fn accent_badge(theme: &Theme) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(Background::Color(Color::from_rgba(0.45, 0.50, 0.96, 0.18)));
    style.border = Border {
        color: accent(),
        width: 1.0,
        radius: 8.0.into(),
    };
    style.text_color = Some(Color::from_rgb(0.78, 0.80, 1.0));
    style
}

/// Background for an added diff line (tuned for black theme).
pub fn added_background() -> Background {
    Background::Color(Color::from_rgba(0.15, 0.45, 0.26, 0.50))
}

/// Background for a removed diff line (tuned for black theme).
pub fn removed_background() -> Background {
    Background::Color(Color::from_rgba(0.52, 0.18, 0.20, 0.50))
}

/// Background for a hunk header line.
pub fn hunk_background() -> Background {
    Background::Color(Color::from_rgba(0.32, 0.38, 0.62, 0.38))
}

/// Rounded diff row with the given background.
pub fn diff_row(background: Background) -> container::Style {
    container::Style {
        background: Some(background),
        border: Border {
            radius: 4.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Floating right-click context menu card.
///
/// Lifted above `card` with a stronger shadow so it reads as a native
/// popup menu next to the mouse instead of an inline panel.
pub fn context_menu(theme: &Theme) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(Background::Color(Color::from_rgb(0.13, 0.13, 0.17)));
    style.border = Border {
        color: border_color(),
        width: 1.0,
        radius: 12.0.into(),
    };
    style.shadow = iced::Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.55),
        offset: iced::Vector::new(0.0, 10.0),
        blur_radius: 28.0,
    };
    style.text_color = Some(text_primary());
    style
}

/// Thin divider line between context menu sections.
pub fn menu_divider(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(1.0, 1.0, 1.0, 0.08))),
        ..Default::default()
    }
}

/// Floating toast notification near the bottom edge.
///
/// A dark pill with a soft shadow and a tinted border per severity, so it
/// reads as an overlay instead of pushing the layout around.
pub fn toast_container(theme: &Theme, kind: super::state::ToastKind) -> container::Style {
    use super::state::ToastKind;
    let mut style = container::rounded_box(theme);
    let (background, border) = match kind {
        ToastKind::Success => (
            Color::from_rgba(0.10, 0.30, 0.18, 0.96),
            Color::from_rgb(0.32, 0.72, 0.42),
        ),
        ToastKind::Error => (
            Color::from_rgba(0.38, 0.12, 0.14, 0.96),
            Color::from_rgb(0.90, 0.35, 0.38),
        ),
        ToastKind::Info => (Color::from_rgba(0.09, 0.09, 0.13, 0.96), border_color()),
    };
    style.background = Some(Background::Color(background));
    style.border = Border {
        color: border,
        width: 1.0,
        radius: 18.0.into(),
    };
    style.shadow = iced::Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
        offset: iced::Vector::new(0.0, 8.0),
        blur_radius: 24.0,
    };
    style.text_color = Some(Color::WHITE);
    style
}

// ---------------------------------------------------------------------------
// Buttons
// ---------------------------------------------------------------------------

/// Primary indigo action button (Commit, Save).
pub fn primary_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::primary(theme, status);
    let background = match status {
        button::Status::Hovered => accent_hover(),
        button::Status::Pressed => accent_pressed(),
        button::Status::Disabled => Color::from_rgb(0.28, 0.28, 0.34),
        button::Status::Active => accent(),
    };
    style.background = Some(Background::Color(background));
    style.text_color = Color::WHITE;
    style.border = Border {
        radius: 8.0.into(),
        ..Default::default()
    };
    style
}

/// Left half of the split Commit button (main action).
///
/// Shares the primary indigo look but rounds only the left corners so it
/// visually joins the chevron toggle on its right.
pub fn primary_split_main(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = primary_button(theme, status);
    style.border.radius = iced::border::left(8.0);
    style
}

/// Right half of the split Commit button (menu toggle).
///
/// Shares the primary indigo look but rounds only the right corners so it
/// visually joins the main Commit action on its left. The idle background is
/// a touch darker than the main half, leaving a subtle hairline separation
/// between the two halves; hover and pressed states reunite them.
pub fn primary_split_toggle(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = primary_button(theme, status);
    if matches!(status, button::Status::Active) {
        style.background = Some(Background::Color(Color::from_rgb(0.40, 0.45, 0.88)));
    }
    style.border.radius = iced::border::right(8.0);
    style
}

/// Danger entry inside a floating dropdown menu (discard actions).
///
/// Borderless variant of `danger_button` tuned for menu cards: soft red tint
/// with red text at rest, solid red with white text on hover/press, so the
/// menu matches the dark surfaces instead of drawing a heavy red outline.
pub fn dropdown_danger_item(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::danger(theme, status);
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => {
            (Color::from_rgb(0.68, 0.22, 0.24), Color::WHITE)
        }
        button::Status::Disabled => (
            Color::from_rgba(1.0, 1.0, 1.0, 0.02),
            Color::from_rgb(0.50, 0.50, 0.55),
        ),
        button::Status::Active => (
            Color::from_rgba(0.85, 0.30, 0.33, 0.16),
            Color::from_rgb(1.0, 0.55, 0.57),
        ),
    };
    style.background = Some(Background::Color(background));
    style.text_color = text_color;
    style.border = Border {
        radius: 8.0.into(),
        ..Default::default()
    };
    style
}

/// Neutral entry inside a floating dropdown menu (stash actions).
///
/// Borderless soft entry matching the dark menu card: subtle surface at
/// rest, indigo tint on hover/press.
pub fn dropdown_item(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::secondary(theme, status);
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => {
            (Color::from_rgba(0.45, 0.50, 0.96, 0.22), Color::WHITE)
        }
        button::Status::Disabled => (
            Color::from_rgba(1.0, 1.0, 1.0, 0.02),
            Color::from_rgb(0.50, 0.50, 0.55),
        ),
        button::Status::Active => (Color::from_rgba(1.0, 1.0, 1.0, 0.06), text_primary()),
    };
    style.background = Some(Background::Color(background));
    style.text_color = text_color;
    style.border = Border {
        radius: 8.0.into(),
        ..Default::default()
    };
    style
}

/// Left half of a split dropdown entry (main action).
///
/// Shares the neutral `dropdown_item` look but rounds only the left corners
/// so it visually joins the redirect toggle on its right, like the Commit
/// split button.
pub fn dropdown_split_main(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = dropdown_item(theme, status);
    style.border.radius = iced::border::left(8.0);
    style
}

/// Right half of a split dropdown entry (redirect toggle).
///
/// Shares the neutral `dropdown_item` look but rounds only the right corners
/// so it visually joins the main action on its left, like the Commit split
/// button.
pub fn dropdown_split_toggle(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = dropdown_item(theme, status);
    style.border.radius = iced::border::right(8.0);
    style
}

/// Soft neutral button (Refresh, Stage all, toggles).
pub fn soft_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::secondary(theme, status);
    let background = match status {
        button::Status::Hovered => surface_raised(),
        button::Status::Pressed => surface(),
        button::Status::Disabled => Color::from_rgba(1.0, 1.0, 1.0, 0.03),
        button::Status::Active => Color::from_rgba(1.0, 1.0, 1.0, 0.06),
    };
    style.background = Some(Background::Color(background));
    style.text_color = text_primary();
    style.border = Border {
        color: border_color(),
        width: 1.0,
        radius: 8.0.into(),
    };
    style
}

/// Danger button with soft red idle state and strong red hover.
pub fn danger_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::danger(theme, status);
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => {
            (Color::from_rgb(0.68, 0.22, 0.24), Color::WHITE)
        }
        button::Status::Disabled => (
            Color::from_rgba(1.0, 1.0, 1.0, 0.03),
            Color::from_rgb(0.50, 0.50, 0.55),
        ),
        button::Status::Active => (
            Color::from_rgba(0.85, 0.30, 0.33, 0.16),
            Color::from_rgb(1.0, 0.55, 0.57),
        ),
    };
    style.background = Some(Background::Color(background));
    style.text_color = text_color;
    style.border = Border {
        color: Color::from_rgba(0.90, 0.35, 0.38, 0.45),
        width: 1.0,
        radius: 8.0.into(),
    };
    style
}

/// Active (selected) tab button.
pub fn tab_active(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::primary(theme, status);
    style.background = Some(Background::Color(Color::from_rgba(0.45, 0.50, 0.96, 0.25)));
    style.text_color = Color::WHITE;
    style.border = Border {
        color: accent(),
        width: 1.0,
        radius: 8.0.into(),
    };
    style
}

/// Inactive tab button.
pub fn tab_inactive(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = soft_button(theme, status);
    style.border.radius = 8.0.into();
    style
}

/// Small tab close (x) button.
pub fn close_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::text(theme, status);
    if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        style.text_color = Color::from_rgb(1.0, 0.50, 0.52);
        style.background = Some(Background::Color(Color::from_rgba(1.0, 0.42, 0.42, 0.12)));
    } else {
        style.text_color = text_muted();
    }
    style.border = Border {
        radius: 6.0.into(),
        ..Default::default()
    };
    style
}

/// Compact icon button for per-file actions (stage, unstage).
pub fn icon_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = soft_button(theme, status);
    style.border.radius = 6.0.into();
    style
}

/// Full-width blue button for collapsed diff gaps.
///
/// It mirrors the hunk header rows so the placeholder looks like a regular
/// diff line while staying clearly clickable.
pub fn hunk_gap_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::primary(theme, status);
    let background = match status {
        button::Status::Hovered => Color::from_rgba(0.38, 0.45, 0.75, 0.55),
        button::Status::Pressed => Color::from_rgba(0.26, 0.31, 0.52, 0.55),
        button::Status::Disabled => Color::from_rgba(0.32, 0.38, 0.62, 0.25),
        button::Status::Active => Color::from_rgba(0.32, 0.38, 0.62, 0.38),
    };
    style.background = Some(Background::Color(background));
    style.text_color = text_primary();
    style.border = Border {
        color: Color::from_rgba(0.42, 0.70, 1.0, 0.45),
        width: 1.0,
        radius: 4.0.into(),
    };
    style
}

/// Compact danger icon button for per-file discard.
pub fn danger_icon_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = danger_button(theme, status);
    style.border.radius = 6.0.into();
    style
}

/// Dark tooltip bubble for icon buttons.
pub fn tooltip_bubble(theme: &Theme) -> container::Style {
    let mut style = container::rounded_box(theme);
    style.background = Some(Background::Color(Color::from_rgb(0.05, 0.05, 0.08)));
    style.border = Border {
        color: border_color(),
        width: 1.0,
        radius: 6.0.into(),
    };
    style.text_color = Some(text_primary());
    style
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// Rounded single-line input matching the dark card surfaces.
pub fn rounded_input(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = text_input::default(theme, status);
    style.background = Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.30));
    style.border = Border {
        color: border_color(),
        width: 1.0,
        radius: 8.0.into(),
    };
    style.value = text_primary();
    style.placeholder = text_muted();
    style.selection = accent();
    style
}

/// Rounded multi-line editor matching the dark card surfaces.
pub fn rounded_editor(theme: &Theme, status: text_editor::Status) -> text_editor::Style {
    let mut style = text_editor::default(theme, status);
    style.background = Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.30));
    style.border = Border {
        color: border_color(),
        width: 1.0,
        radius: 8.0.into(),
    };
    style
}

/// Borderless single-line editor for inline diff rows.
///
/// Transparent so the added/context row tint behind the editor remains
/// visible.
pub fn inline_editor(theme: &Theme, status: text_editor::Status) -> text_editor::Style {
    let mut style = text_editor::default(theme, status);
    style.background = Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.0));
    style.border = Border {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.0),
        width: 0.0,
        radius: 4.0.into(),
    };
    style.value = text_primary();
    style.placeholder = text_muted();
    style.selection = accent();
    style
}
