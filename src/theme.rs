//! Design tokens for the GPUI interface.
//!
//! Ported from the former `src/app/styles.rs` (iced): every color below
//! keeps the exact float components the iced theme used, now expressed as
//! `gpui::Rgba` values with public float channels. Radii, spacing and
//! text sizes collect the constants the views applied inline so styling
//! stays in one place instead of being repeated at call sites.

use crate::app::state::ToastKind;
use crate::git::FileChangeKind;
use gpui::Rgba;

/// Build a color from float channels in `0.0..=1.0` (the same values the
/// iced theme passed to `Color::from_rgb`/`from_rgba`).
const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Rgba {
    Rgba { r, g, b, a }
}

/// Opaque color from float channels.
const fn rgb(r: f32, g: f32, b: f32) -> Rgba {
    rgba(r, g, b, 1.0)
}

// ---------------------------------------------------------------------------
// Palette (ported from styles.rs)
// ---------------------------------------------------------------------------

/// Window background: darker than every card surface.
pub fn background() -> Rgba {
    rgb(0.055, 0.055, 0.075)
}

/// Card / panel surface on near-black backgrounds.
pub fn surface() -> Rgba {
    rgb(0.105, 0.105, 0.135)
}

/// Slightly lifted surface for rows, tabs and hover states.
pub fn surface_raised() -> Rgba {
    rgb(0.145, 0.145, 0.185)
}

/// Soft 1px border used by cards and inputs.
pub fn border_color() -> Rgba {
    rgb(0.245, 0.245, 0.305)
}

/// Primary indigo accent.
pub fn accent() -> Rgba {
    rgb(0.45, 0.50, 0.96)
}

/// Accent on hover.
pub fn accent_hover() -> Rgba {
    rgb(0.55, 0.60, 1.0)
}

/// Accent while pressed.
pub fn accent_pressed() -> Rgba {
    rgb(0.35, 0.39, 0.84)
}

/// Idle background of the split-button toggle half (slightly darker than
/// the main half so a hairline separation reads between them).
pub fn accent_split_idle() -> Rgba {
    rgb(0.40, 0.45, 0.88)
}

/// Disabled button background.
pub fn disabled_surface() -> Rgba {
    rgb(0.28, 0.28, 0.34)
}

/// Primary text on dark surfaces.
pub fn text_primary() -> Rgba {
    rgb(0.93, 0.93, 0.96)
}

/// Dimmed secondary text.
pub fn text_muted() -> Rgba {
    rgb(0.60, 0.62, 0.70)
}

/// Placeholder text in editors (muted tone at reduced alpha, readable on
/// the near-black input background).
pub fn placeholder_color() -> Rgba {
    rgba(0.62, 0.64, 0.72, 0.65)
}

/// Text on accent/danger solid backgrounds.
pub fn text_on_accent() -> Rgba {
    rgb(1.0, 1.0, 1.0)
}

/// Soft black input background (30% black over the card surface).
pub fn input_background() -> Rgba {
    rgba(0.0, 0.0, 0.0, 0.30)
}

/// Floating context-menu surface, lifted above `surface`.
pub fn context_menu_surface() -> Rgba {
    rgb(0.13, 0.13, 0.17)
}

/// Hairline divider between context-menu sections.
pub fn menu_divider() -> Rgba {
    rgba(1.0, 1.0, 1.0, 0.08)
}

/// Dark tooltip bubble background.
pub fn tooltip_background() -> Rgba {
    rgb(0.05, 0.05, 0.08)
}

/// Status badge text colors (bright enough for dark backgrounds).
pub fn status_color(kind: FileChangeKind) -> Rgba {
    match kind {
        FileChangeKind::Modified => rgb(1.0, 0.80, 0.30),
        FileChangeKind::Added => rgb(0.35, 0.90, 0.50),
        FileChangeKind::Deleted => rgb(1.0, 0.42, 0.42),
        FileChangeKind::Renamed => rgb(0.42, 0.70, 1.0),
        FileChangeKind::TypeChanged => rgb(0.78, 0.60, 1.0),
        FileChangeKind::Untracked => rgb(0.60, 0.85, 0.60),
    }
}

/// Soft tinted background behind a status badge (same hue, low alpha).
pub fn status_tint(kind: FileChangeKind) -> Rgba {
    match kind {
        FileChangeKind::Modified => rgba(1.0, 0.80, 0.30, 0.14),
        FileChangeKind::Added => rgba(0.35, 0.90, 0.50, 0.14),
        FileChangeKind::Deleted => rgba(1.0, 0.42, 0.42, 0.14),
        FileChangeKind::Renamed => rgba(0.42, 0.70, 1.0, 0.14),
        FileChangeKind::TypeChanged => rgba(0.78, 0.60, 1.0, 0.16),
        FileChangeKind::Untracked => rgba(0.60, 0.85, 0.60, 0.14),
    }
}

/// Background for an added diff line (tuned for black theme).
pub fn added_background() -> Rgba {
    rgba(0.15, 0.45, 0.26, 0.50)
}

/// Background for a removed diff line (tuned for black theme).
pub fn removed_background() -> Rgba {
    rgba(0.52, 0.18, 0.20, 0.50)
}

/// Background for a hunk header line.
pub fn hunk_background() -> Rgba {
    rgba(0.32, 0.38, 0.62, 0.38)
}

/// Accent badge text for commit short ids in the history list.
pub fn accent_badge_text() -> Rgba {
    rgb(0.78, 0.80, 1.0)
}

/// Accent badge tint behind commit short ids.
pub fn accent_badge_tint() -> Rgba {
    rgba(0.45, 0.50, 0.96, 0.18)
}

/// (background, border) for the floating toast pill, by severity.
pub fn toast_colors(kind: ToastKind) -> (Rgba, Rgba) {
    match kind {
        ToastKind::Success => (rgba(0.10, 0.30, 0.18, 0.96), rgb(0.32, 0.72, 0.42)),
        ToastKind::Error => (rgba(0.38, 0.12, 0.14, 0.96), rgb(0.90, 0.35, 0.38)),
        ToastKind::Info => (rgba(0.09, 0.09, 0.13, 0.96), border_color()),
    }
}

// ---------------------------------------------------------------------------
// Button state colors (ported from the iced button styles)
// ---------------------------------------------------------------------------

/// Primary indigo button background for the given interaction state.
pub fn primary_button_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        disabled_surface()
    } else if pressed {
        accent_pressed()
    } else if hovered {
        accent_hover()
    } else {
        accent()
    }
}

/// Soft neutral button background for the given interaction state.
pub fn soft_button_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgba(1.0, 1.0, 1.0, 0.03)
    } else if pressed {
        surface()
    } else if hovered {
        surface_raised()
    } else {
        rgba(1.0, 1.0, 1.0, 0.06)
    }
}

/// Danger button background for the given interaction state.
pub fn danger_button_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgba(1.0, 1.0, 1.0, 0.03)
    } else if hovered || pressed {
        rgb(0.68, 0.22, 0.24)
    } else {
        rgba(0.85, 0.30, 0.33, 0.16)
    }
}

/// Danger button text color for the given interaction state.
pub fn danger_button_text(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgb(0.50, 0.50, 0.55)
    } else if hovered || pressed {
        text_on_accent()
    } else {
        rgb(1.0, 0.55, 0.57)
    }
}

/// Danger button border color.
pub fn danger_button_border() -> Rgba {
    rgba(0.90, 0.35, 0.38, 0.45)
}

/// Active (selected) tab background.
pub fn tab_active_color() -> Rgba {
    rgba(0.45, 0.50, 0.96, 0.25)
}

/// Small close-button tint while hovered or pressed.
#[allow(dead_code)] // hover styling for tab-close lands with polish work
pub fn close_button_hover() -> Rgba {
    rgb(1.0, 0.50, 0.52)
}

/// Collapsed diff-gap button background for the given interaction state.
pub fn hunk_gap_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgba(0.32, 0.38, 0.62, 0.25)
    } else if hovered {
        rgba(0.38, 0.45, 0.75, 0.55)
    } else if pressed {
        rgba(0.26, 0.31, 0.52, 0.55)
    } else {
        rgba(0.32, 0.38, 0.62, 0.38)
    }
}

/// Collapsed diff-gap button border color.
pub fn hunk_gap_border() -> Rgba {
    rgba(0.42, 0.70, 1.0, 0.45)
}

/// Row background for file entries.
pub fn row_background() -> Rgba {
    rgba(1.0, 1.0, 1.0, 0.025)
}

/// Faint border around file-entry rows.
pub fn row_border() -> Rgba {
    rgba(1.0, 1.0, 1.0, 0.05)
}

// ---------------------------------------------------------------------------
// Radii, spacing and text sizes
// ---------------------------------------------------------------------------

/// Corner radius of large cards (panels, commit box, diff view).
pub const RADIUS_CARD: f32 = 12.0;
/// Corner radius of context-menu cards.
pub const RADIUS_MENU: f32 = 12.0;
/// Corner radius of the floating toast pill.
pub const RADIUS_TOAST: f32 = 18.0;
/// Corner radius of buttons and input fields.
pub const RADIUS_BUTTON: f32 = 8.0;
/// Corner radius of text inputs/editors.
pub const RADIUS_INPUT: f32 = 8.0;
/// Corner radius of file-list rows.
pub const RADIUS_ROW: f32 = 8.0;
/// Corner radius of status badges.
pub const RADIUS_BADGE: f32 = 10.0;
/// Corner radius of compact icon buttons.
pub const RADIUS_ICON_BUTTON: f32 = 6.0;
/// Corner radius of diff rows.
pub const RADIUS_DIFF_ROW: f32 = 4.0;

// The spacing scale below mirrors GPUI's built-in spacing helpers
// (gap_1/p_2/p_3...) that current views use; the tokens stay as the
// canonical scale for explicit-pixel call sites.
#[allow(dead_code)]
/// Smallest padding/gap step.
pub const SPACE_XS: f32 = 4.0;
#[allow(dead_code)]
/// Standard padding/gap step.
pub const SPACE_SM: f32 = 8.0;
#[allow(dead_code)]
/// Large padding/gap step.
pub const SPACE_MD: f32 = 12.0;
#[allow(dead_code)]
/// Panel padding step.
pub const SPACE_LG: f32 = 16.0;
/// Card content padding used by the commit/diff cards.
pub const SPACE_CARD: f32 = 14.0;

/// Width of the left-hand pane (file list + commit panel).
pub const PANE_WIDTH: f32 = 400.0;

/// Section-label text size (for example `CHANGES`, `COMMIT ACTIONS`).
pub const TEXT_SIZE_SECTION: f32 = 10.0;
/// Status-badge letter text size.
pub const TEXT_SIZE_BADGE: f32 = 11.0;
/// Button label text size.
pub const TEXT_SIZE_BUTTON: f32 = 12.0;
/// Default body text size.
pub const TEXT_SIZE_BODY: f32 = 13.0;
/// Prominent row/title text size.
pub const TEXT_SIZE_TITLE: f32 = 14.0;
/// Large heading text size (historic commit title).
pub const TEXT_SIZE_HEADING: f32 = 18.0;
