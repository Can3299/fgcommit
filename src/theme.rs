//! Design tokens for the GPUI interface.
//!
//! Built on the core palette `#101215` (editor canvas), `#131418`
//! (sidebar/chrome surfaces), `#fdfdfd` (primary text) and `#9dbcfa`
//! (accent). The remaining tokens are tints/shades derived from
//! those four, plus the semantic diff/status hues the git views
//! need to stay distinguishable. Radii stay small and mostly flat;
//! spacing and text sizes are unchanged layout constants.

use crate::app::state::{ToastKind, repository_color_index};
use crate::git::FileChangeKind;
use gpui::Rgba;
use std::path::Path;

/// Build a color from float channels in `0.0..=1.0`.
const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Rgba {
    Rgba { r, g, b, a }
}

/// Opaque color from float channels.
const fn rgb(r: f32, g: f32, b: f32) -> Rgba {
    rgba(r, g, b, 1.0)
}

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Window/editor background: `#101215`, the darkest canvas tone;
/// the right diff pane sits directly on it.
pub fn background() -> Rgba {
    rgb(0.063, 0.071, 0.082)
}

/// Sidebar surface: `#131418`, one step above the canvas. The left
/// pane sits on it.
pub fn surface() -> Rgba {
    rgb(0.075, 0.078, 0.094)
}

/// Slightly lifted surface for cards and the header chrome bar:
/// `#131418` lightened toward `#fdfdfd` so cards stay legible
/// inside the sidebar.
pub fn surface_raised() -> Rgba {
    rgb(0.102, 0.106, 0.125)
}

/// Hairline divider/border used by cards and inputs: `#fdfdfd` at
/// low alpha over dark surfaces.
pub fn border_color() -> Rgba {
    rgba(0.992, 0.992, 0.992, 0.08)
}

/// Primary accent: `#9dbcfa`.
pub fn accent() -> Rgba {
    rgb(0.616, 0.737, 0.980)
}

/// Accent on hover: `#9dbcfa` lightened toward `#fdfdfd`.
pub fn accent_hover() -> Rgba {
    rgb(0.710, 0.800, 0.984)
}

/// Accent while pressed: `#9dbcfa` darkened toward `#101215`.
pub fn accent_pressed() -> Rgba {
    rgb(0.518, 0.616, 0.820)
}

/// Idle background of the split-button toggle half (slightly darker than
/// the main half so a hairline separation reads between them).
pub fn accent_split_idle() -> Rgba {
    rgb(0.573, 0.682, 0.910)
}

/// Disabled button background.
pub fn disabled_surface() -> Rgba {
    rgb(0.149, 0.153, 0.173)
}

/// Primary text on dark surfaces: `#fdfdfd`.
pub fn text_primary() -> Rgba {
    rgb(0.992, 0.992, 0.992)
}

/// Dimmed secondary text: `#fdfdfd` blended halfway toward the
/// canvas tone.
pub fn text_muted() -> Rgba {
    rgb(0.545, 0.549, 0.557)
}

/// Placeholder text in editors (muted tone at reduced alpha, readable on
/// the near-black input background).
pub fn placeholder_color() -> Rgba {
    rgba(0.545, 0.549, 0.557, 0.55)
}

/// Text on dark solid backgrounds (toasts, danger buttons): `#fdfdfd`.
pub fn text_on_accent() -> Rgba {
    rgb(0.992, 0.992, 0.992)
}

/// Text on the light `#9dbcfa` accent fills (primary buttons): the
/// `#101215` canvas tone, for contrast on the light blue.
pub fn text_on_light_accent() -> Rgba {
    background()
}

/// Editor inset background: the `#101215` canvas tone over the card.
pub fn input_background() -> Rgba {
    rgba(0.063, 0.071, 0.082, 0.90)
}

/// Text-selection highlight in the editors (accent `#9dbcfa` at low alpha).
pub fn selection_color() -> Rgba {
    rgba(0.616, 0.737, 0.980, 0.22)
}

/// Floating context-menu surface, lifted above `surface`.
pub fn context_menu_surface() -> Rgba {
    rgb(0.129, 0.133, 0.157)
}

/// Hairline divider between context-menu sections.
pub fn menu_divider() -> Rgba {
    rgba(1.0, 1.0, 1.0, 0.08)
}

/// Dark tooltip bubble background (the editor canvas tone).
pub fn tooltip_background() -> Rgba {
    background()
}

/// Status badge text colors (bright enough for dark backgrounds).
pub fn status_color(kind: FileChangeKind) -> Rgba {
    match kind {
        FileChangeKind::Modified => rgb(0.92, 0.75, 0.36),
        FileChangeKind::Added => rgb(0.42, 0.82, 0.55),
        FileChangeKind::Deleted => rgb(0.92, 0.50, 0.50),
        FileChangeKind::Renamed => rgb(0.45, 0.68, 0.88),
        FileChangeKind::TypeChanged => rgb(0.72, 0.62, 0.90),
        FileChangeKind::Untracked => rgb(0.58, 0.78, 0.62),
        FileChangeKind::Conflicted => rgb(0.95, 0.45, 0.35),
        FileChangeKind::Submodule => rgb(0.55, 0.65, 0.95),
    }
}

/// Soft tinted background behind a status badge (same hue, low alpha).
pub fn status_tint(kind: FileChangeKind) -> Rgba {
    match kind {
        FileChangeKind::Modified => rgba(0.92, 0.75, 0.36, 0.14),
        FileChangeKind::Added => rgba(0.42, 0.82, 0.55, 0.14),
        FileChangeKind::Deleted => rgba(0.92, 0.50, 0.50, 0.14),
        FileChangeKind::Renamed => rgba(0.45, 0.68, 0.88, 0.14),
        FileChangeKind::TypeChanged => rgba(0.72, 0.62, 0.90, 0.15),
        FileChangeKind::Untracked => rgba(0.58, 0.78, 0.62, 0.14),
        FileChangeKind::Conflicted => rgba(0.95, 0.45, 0.35, 0.16),
        FileChangeKind::Submodule => rgba(0.55, 0.65, 0.95, 0.14),
    }
}

/// Sidebar surface for the right-hand repositories rail: the divider
/// and dark canvas tone separate it from the diff pane beside it.
pub fn repo_sidebar_background() -> Rgba {
    background()
}

/// Shared avatar palette: light tints paired with the dark canvas
/// tone as text, matching the accent button pairing.
const AVATAR_PALETTE: &[(f32, f32, f32)] = &[
    (0.616, 0.737, 0.980), // accent blue
    (0.420, 0.820, 0.550), // green
    (0.920, 0.750, 0.360), // amber
    (0.950, 0.580, 0.600), // rose
    (0.720, 0.620, 0.900), // violet
    (0.450, 0.680, 0.880), // sky
    (0.950, 0.450, 0.350), // coral
    (0.580, 0.780, 0.620), // mint
];

/// Number of colors in the shared avatar palette (repository color
/// overrides are stored as an index into this palette).
pub const REPO_AVATAR_COLOR_COUNT: usize = AVATAR_PALETTE.len();

/// (background, text) colors for the palette entry at `index`
/// (reduced modulo the palette size).
pub fn repo_avatar_color_at(index: usize) -> (Rgba, Rgba) {
    let (r, g, b) = AVATAR_PALETTE[index % AVATAR_PALETTE.len()];
    (rgb(r, g, b), background())
}

/// A random avatar palette index (time-seeded), used when a brand-new
/// account has a typed name but no email to derive a stable avatar
/// color from yet. Assigned once per draft, then kept stable.
pub fn random_avatar_color_index() -> usize {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    (nanos % REPO_AVATAR_COLOR_COUNT as u128) as usize
}

/// (background, text) colors for a repository avatar box, chosen by a
/// stable hash of the canonical path so a repository keeps its color
/// across runs and list reordering.
pub fn repo_avatar_colors(path: &Path) -> (Rgba, Rgba) {
    repo_avatar_color_at(repository_color_index(path))
}

/// Repository avatar colors with an optional user-chosen palette
/// override: `Some(index)` wins, `None` falls back to the stable
/// path hash.
pub fn repo_avatar_colors_with_override(path: &Path, color_index: Option<usize>) -> (Rgba, Rgba) {
    match color_index {
        Some(index) => repo_avatar_color_at(index),
        None => repo_avatar_colors(path),
    }
}

/// (background, text) colors for a git identity avatar, chosen by a
/// stable hash of the email so a person keeps their color across
/// repositories and runs.
pub fn identity_avatar_colors(email: &str) -> (Rgba, Rgba) {
    let (r, g, b) =
        AVATAR_PALETTE[crate::app::state::stable_color_index(email) % AVATAR_PALETTE.len()];
    (rgb(r, g, b), background())
}

/// Lightened avatar background for the hover state.
pub fn repo_avatar_hover_color(background: Rgba) -> Rgba {
    rgba(
        (background.r * 1.12 + 0.04).min(1.0),
        (background.g * 1.12 + 0.04).min(1.0),
        (background.b * 1.12 + 0.04).min(1.0),
        background.a,
    )
}

/// Darkened avatar background for the pressed state.
pub fn repo_avatar_pressed_color(background: Rgba) -> Rgba {
    rgba(
        (background.r * 0.82).max(0.0),
        (background.g * 0.82).max(0.0),
        (background.b * 0.82).max(0.0),
        background.a,
    )
}

/// Background for an added diff line (tuned for the dark canvas).
pub fn added_background() -> Rgba {
    rgba(0.20, 0.50, 0.32, 0.35)
}

/// Background for a removed diff line (tuned for the dark canvas).
pub fn removed_background() -> Rgba {
    rgba(0.55, 0.24, 0.25, 0.35)
}

/// Background for a hunk header line (accent `#9dbcfa` at low alpha).
pub fn hunk_background() -> Rgba {
    rgba(0.616, 0.737, 0.980, 0.14)
}

/// Accent badge text for commit short ids in the history list: `#9dbcfa`.
pub fn accent_badge_text() -> Rgba {
    rgb(0.616, 0.737, 0.980)
}

/// Accent badge tint behind commit short ids.
pub fn accent_badge_tint() -> Rgba {
    rgba(0.616, 0.737, 0.980, 0.16)
}

/// (background, border) for the floating toast pill, by severity.
pub fn toast_colors(kind: ToastKind) -> (Rgba, Rgba) {
    match kind {
        ToastKind::Success => (rgba(0.08, 0.22, 0.14, 0.96), rgb(0.35, 0.65, 0.45)),
        ToastKind::Error => (rgba(0.30, 0.11, 0.12, 0.96), rgb(0.85, 0.38, 0.40)),
        ToastKind::Info => (rgba(0.10, 0.11, 0.14, 0.96), border_color()),
    }
}

// ---------------------------------------------------------------------------
// Button state colors
// ---------------------------------------------------------------------------

/// Primary accent button background for the given interaction state.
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

/// Soft neutral (ghost) button background for the given interaction
/// state: translucent white over any surface, as in the reference.
pub fn soft_button_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgba(1.0, 1.0, 1.0, 0.02)
    } else if pressed {
        rgba(1.0, 1.0, 1.0, 0.12)
    } else if hovered {
        rgba(1.0, 1.0, 1.0, 0.09)
    } else {
        rgba(1.0, 1.0, 1.0, 0.04)
    }
}

/// Danger button background for the given interaction state.
pub fn danger_button_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgba(1.0, 1.0, 1.0, 0.02)
    } else if hovered || pressed {
        rgb(0.62, 0.24, 0.26)
    } else {
        rgba(0.85, 0.32, 0.34, 0.14)
    }
}

/// Danger button text color for the given interaction state.
pub fn danger_button_text(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgb(0.48, 0.49, 0.53)
    } else if hovered || pressed {
        text_on_accent()
    } else {
        rgb(0.95, 0.58, 0.60)
    }
}

/// Danger button border color.
pub fn danger_button_border() -> Rgba {
    rgba(0.88, 0.36, 0.38, 0.40)
}

/// Success (green confirm) button background for the given interaction
/// state, built from the palette green used for added statuses.
pub fn success_button_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        disabled_surface()
    } else if pressed {
        rgb(0.34, 0.67, 0.45)
    } else if hovered {
        rgb(0.50, 0.88, 0.61)
    } else {
        rgb(0.42, 0.82, 0.55)
    }
}

/// Text color on a success button: the dark canvas tone on the light
/// green fill (the avatar palette pairing), muted while disabled.
pub fn success_button_text(disabled: bool) -> Rgba {
    if disabled {
        rgb(0.48, 0.49, 0.53)
    } else {
        background()
    }
}

/// Active (selected) tab background: the editor canvas tone, so the
/// active tab merges into the pane below it (reference behavior).
pub fn tab_active_color() -> Rgba {
    background()
}

/// Small close-button tint while hovered or pressed.
#[allow(dead_code)] // hover styling for tab-close lands with polish work
pub fn close_button_hover() -> Rgba {
    rgb(0.95, 0.55, 0.57)
}

/// Collapsed diff-gap button background for the given interaction state.
pub fn hunk_gap_color(hovered: bool, pressed: bool, disabled: bool) -> Rgba {
    if disabled {
        rgba(0.616, 0.737, 0.980, 0.14)
    } else if hovered {
        rgba(0.616, 0.737, 0.980, 0.35)
    } else if pressed {
        rgba(0.518, 0.616, 0.820, 0.35)
    } else {
        rgba(0.616, 0.737, 0.980, 0.20)
    }
}

/// Collapsed diff-gap button border color.
pub fn hunk_gap_border() -> Rgba {
    rgba(0.616, 0.737, 0.980, 0.40)
}

/// Scrollbar track background (Changes list when it overflows).
pub fn scrollbar_track_color() -> Rgba {
    rgba(1.0, 1.0, 1.0, 0.04)
}

/// Scrollbar thumb color: the accent at reduced alpha.
pub fn scrollbar_thumb_color() -> Rgba {
    rgba(0.616, 0.737, 0.980, 0.55)
}

/// Row background for file entries.
pub fn row_background() -> Rgba {
    rgba(1.0, 1.0, 1.0, 0.03)
}

/// Faint border around file-entry rows.
pub fn row_border() -> Rgba {
    rgba(1.0, 1.0, 1.0, 0.06)
}

// ---------------------------------------------------------------------------
// Radii, spacing and text sizes
// ---------------------------------------------------------------------------

/// Corner radius of large cards (panels, commit box, diff view).
pub const RADIUS_CARD: f32 = 6.0;
/// Corner radius of context-menu cards.
pub const RADIUS_MENU: f32 = 8.0;
/// Corner radius of the floating toast pill.
pub const RADIUS_TOAST: f32 = 10.0;
/// Corner radius of buttons and input fields.
pub const RADIUS_BUTTON: f32 = 6.0;
/// Corner radius of text inputs/editors.
pub const RADIUS_INPUT: f32 = 6.0;
/// Corner radius of file-list rows.
pub const RADIUS_ROW: f32 = 6.0;
/// Corner radius of status badges.
pub const RADIUS_BADGE: f32 = 6.0;
/// Corner radius of compact icon buttons.
pub const RADIUS_ICON_BUTTON: f32 = 4.0;
/// Corner radius of diff rows.
pub const RADIUS_DIFF_ROW: f32 = 3.0;
/// Corner radius of repository avatar boxes in the sidebar rail.
pub const RADIUS_AVATAR: f32 = 8.0;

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
/// Compact card padding for the commit panel (denser than `SPACE_CARD`).
pub const SPACE_CARD_COMPACT: f32 = 10.0;
/// Compact inset padding for the commit panel's secondary-actions menu.
pub const SPACE_MENU_COMPACT: f32 = 6.0;

/// Height of the primary split Commit button row (main button + chevron).
pub const BUTTON_HEIGHT_PRIMARY: f32 = 30.0;
/// Height of the secondary buttons in the commit panel menu.
pub const BUTTON_HEIGHT_COMPACT: f32 = 26.0;
/// Fixed width of the split-button chevron toggle.
pub const BUTTON_WIDTH_SPLIT_TOGGLE: f32 = 32.0;
/// Fixed width of the menu redirect ("›") buttons.
pub const BUTTON_WIDTH_REDIRECT: f32 = 28.0;
/// Side length of square icon buttons (stage/unstage/discard glyphs,
/// the Changes "i" button, refresh buttons, diff-toolbar icons).
pub const ICON_BUTTON_SIZE: f32 = 24.0;

/// Number of file rows visible in the Changes list before it scrolls.
pub const CHANGES_VISIBLE_ROWS: usize = 5;
/// Fixed height of one file row in the Changes list.
pub const CHANGES_ROW_HEIGHT: f32 = 32.0;
/// Gap between file rows in the Changes list (`gap_1`).
pub const CHANGES_ROW_GAP: f32 = 4.0;
/// Scroll viewport height showing exactly `CHANGES_VISIBLE_ROWS` rows.
pub const CHANGES_MAX_HEIGHT: f32 = CHANGES_VISIBLE_ROWS as f32 * CHANGES_ROW_HEIGHT
    + (CHANGES_VISIBLE_ROWS - 1) as f32 * CHANGES_ROW_GAP;
/// Number of commit rows visible in the History list before it scrolls.
pub const HISTORY_VISIBLE_ROWS: usize = 10;
/// Fixed height of one commit row in the History list (two-line row:
/// title plus author/time).
pub const HISTORY_ROW_HEIGHT: f32 = 48.0;
/// Gap between commit rows in the History list (`gap_1`).
pub const HISTORY_ROW_GAP: f32 = 4.0;
/// Scroll viewport height showing exactly `HISTORY_VISIBLE_ROWS` rows.
pub const HISTORY_MAX_HEIGHT: f32 = HISTORY_VISIBLE_ROWS as f32 * HISTORY_ROW_HEIGHT
    + (HISTORY_VISIBLE_ROWS - 1) as f32 * HISTORY_ROW_GAP;
/// Width of the Changes statistics hover card.
pub const CHANGES_STATS_CARD_WIDTH: f32 = 220.0;
/// Height reserved for the Changes statistics card when clamping its
/// anchored position to the window (the tallest state is the full
/// statistics list plus the truncation note).
pub const CHANGES_STATS_CARD_HEIGHT: f32 = 160.0;
/// Width of the Changes-list scrollbar gutter (track and thumb).
pub const SCROLLBAR_WIDTH: f32 = 8.0;
/// Minimum scrollbar thumb height, so the thumb stays grabbable for
/// very long change lists.
pub const SCROLLBAR_MIN_THUMB_HEIGHT: f32 = 24.0;
/// Side length of the logo shown left of the `FGCommit` header label.
pub const HEADER_ICON_SIZE: f32 = 22.0;
/// Side length of the icon inside the header's Open repo button.
pub const HEADER_BUTTON_ICON_SIZE: f32 = 16.0;

/// Width of the left-hand pane (file list + commit panel).
pub const PANE_WIDTH: f32 = 400.0;
/// Width of the right-hand repositories rail.
pub const REPO_SIDEBAR_WIDTH: f32 = 64.0;
/// Width of the repository right-click menu popup in the sidebar rail.
pub const REPO_CONTEXT_MENU_WIDTH: f32 = 320.0;
/// Estimated height of the repository right-click menu popup, used to
/// clamp its anchored position inside the window.
pub const REPO_CONTEXT_MENU_HEIGHT: f32 = 440.0;
/// Width of the right-hand Remote panel.
pub const REMOTE_SIDEBAR_WIDTH: f32 = 336.0;
/// Side length of one repository avatar box in the rail.
pub const REPO_AVATAR_SIZE: f32 = 40.0;
/// Diameter of the circular git identity avatar in the Remote footer.
pub const PROFILE_AVATAR_SIZE: f32 = 32.0;
/// Height of the remote selector dropdown trigger in the Remote header.
pub const REMOTE_DROPDOWN_TRIGGER_HEIGHT: f32 = 44.0;
/// Width of the remote Settings modal popup.
pub const REMOTE_SETTINGS_WIDTH: f32 = 460.0;
/// Width of the Manage Account modal popup.
pub const PROFILE_SETTINGS_WIDTH: f32 = 420.0;
/// Maximum height of a settings modal popup before its content scrolls.
pub const SETTINGS_POPUP_MAX_HEIGHT: f32 = 560.0;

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
/// Header wordmark text size, matched to [`HEADER_ICON_SIZE`] so the
/// `FGCommit` label beside the logo reads at the same size as the icon.
pub const TEXT_SIZE_LOGO: f32 = 22.0;
/// Large heading text size (historic commit title).
pub const TEXT_SIZE_HEADING: f32 = 18.0;
