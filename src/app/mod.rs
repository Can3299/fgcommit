//! GPUI application entity.
//!
//! Milestone 2 (read-path panels): repository bar, commit panel (title +
//! body editors), changes list with lazy statistics, history list,
//! unified right-pane tab bar, read-only working-copy diff tabs and the
//! historic commit detail view. Stage/commit/stash execution, history
//! context actions and inline diff editing arrive in later milestones;
//! their model state already lives in `state`.
//!
//! All git work runs on GPUI's background executor (`background_spawn`)
//! and is applied on the foreground thread with explicit matching;
//! tasks are detached deliberately (logged on failure) except the
//! polling loop, whose handle is kept in the entity.

pub mod diff_view;
pub mod remote_panel;
pub mod repository_store;
pub mod state;

pub use state::{AppState, ToastKind};

use crate::app::diff_view::{
    DiffViewItem, InlineItem, build_inline_items, collapse_diff_lines, inline_gap_range,
};
use crate::app::remote_panel::RemoteInputs;
use crate::app::repository_store::{
    RemoteOrderPreference, RepositoryAppearancePreference, RepositoryStore,
};
use crate::app::state::RightPanel;
use crate::app::state::{DiffTab, HistoricCommitView, RowKey, reorder_remotes};
use crate::git::{
    CommitDetails, DiffLine, DiffLineKind, FileStatus, HistoricFile, IdentityProfile,
    RemoteCredentialPreference, is_binary_diff, is_truncated_diff,
};
use crate::theme;
use crate::widgets::text_area::TextAreaView;
use crate::widgets::text_field::{TextFieldEvent, TextFieldView};
use gpui::{
    AnyElement, App, AssetSource, Bounds, ClickEvent, ClipboardItem, Context, Entity, EventEmitter,
    FocusHandle, Focusable, KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, PromptLevel, PromptResponse, ScrollHandle, SharedString, Size, Task,
    TitlebarOptions, Window, WindowBounds, WindowOptions, actions, div, img, prelude::*, px, size,
    svg,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

actions!(fgcommit_app, [QuitApp, CloseOverlays]);

actions!(fgcommit_prompt, [PromptCancel]);

/// Default window size: a landscape rectangle sized for the two-pane
/// layout (400px left pane plus the right-hand viewer).
const DEFAULT_WINDOW_WIDTH: f32 = 1280.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;
const MIN_WINDOW_WIDTH: f32 = 960.0;
const MIN_WINDOW_HEIGHT: f32 = 600.0;

/// How often the repository status is polled in the background.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Delay before the working indicator appears. Fast operations finish
/// silently; only longer ones show the indicator.
const WORKING_DELAY: Duration = Duration::from_millis(500);
/// Animation interval of the working indicator spinner.
const SPINNER_INTERVAL: Duration = Duration::from_millis(120);
/// How long success/guidance toasts stay visible.
const INFO_TOAST_DURATION: Duration = Duration::from_secs(3);
/// Error-toast lifetime.
const ERROR_TOAST_DURATION: Duration = Duration::from_secs(5);
/// Delay after the cursor leaves the context menu before it closes.
/// Re-entering the menu cancels the pending close.
const MENU_HOVER_CLOSE_DELAY: Duration = Duration::from_millis(1000);
/// Hover delay before a tooltip appears.
const TOOLTIP_DELAY: Duration = Duration::from_millis(400);
/// Braille spinner frames for the working indicator.
const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Background content-load outcome plus the disk fingerprint captured
/// inside the job before reading (mtime, size).
type ContentLoadResult = Result<(Result<String, String>, Option<(SystemTime, u64)>), String>;

/// Decide the repository to show at startup.
///
/// Precedence: the repository containing the working directory (when
/// discovered) always wins and is added to the list if missing; else
/// the persisted active repository when it still exists; else the
/// first persisted repository that exists; else the first persisted
/// entry (its load will surface the error empty state), or `fallback`
/// when the list is empty. Returns the initial path, the active list
/// entry, and whether the persisted data changed (discovered repo
/// added, or active fell back to an existing entry) so the caller can
/// re-save. `exists` is injected so the decision is testable without
/// touching the filesystem.
fn resolve_startup_repository(
    discovered_cwd: Option<PathBuf>,
    repositories: &[PathBuf],
    stored_active: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
    fallback: &Path,
) -> (PathBuf, Option<PathBuf>, bool) {
    if let Some(discovered) = discovered_cwd {
        let added = !repositories.contains(&discovered);
        let changed = added || stored_active != Some(discovered.as_path());
        return (discovered.clone(), Some(discovered), changed);
    }
    if let Some(active) = stored_active
        && repositories.iter().any(|repo| repo == active)
    {
        if exists(active) {
            return (active.to_path_buf(), Some(active.to_path_buf()), false);
        }
        if let Some(existing) = repositories.iter().find(|repo| exists(repo)) {
            return (existing.clone(), Some(existing.clone()), true);
        }
        return (active.to_path_buf(), Some(active.to_path_buf()), false);
    }
    if let Some(first_existing) = repositories.iter().find(|repo| exists(repo)) {
        return (first_existing.clone(), Some(first_existing.clone()), true);
    }
    match repositories.first() {
        Some(first) => (first.clone(), Some(first.clone()), true),
        None => (fallback.to_path_buf(), None, false),
    }
}

/// Folder name shown after `Repo: ` in the header.
fn repo_folder_name(path: &Path) -> String {
    match path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
    {
        Some(name) => name,
        None => path.display().to_string(),
    }
}

/// Total height of fixed-height list rows (row height plus gaps), used
/// for the custom scrollbar geometry.
fn list_content_height(count: usize, row_height: f32, row_gap: f32) -> f32 {
    if count == 0 {
        0.0
    } else {
        count as f32 * row_height + (count - 1) as f32 * row_gap
    }
}

/// Total height of the Changes rows, used for its custom scrollbar.
fn changes_content_height(file_count: usize) -> f32 {
    list_content_height(
        file_count,
        theme::CHANGES_ROW_HEIGHT,
        theme::CHANGES_ROW_GAP,
    )
}

/// Total height of the History rows, used for its custom scrollbar.
fn history_content_height(commit_count: usize) -> f32 {
    list_content_height(
        commit_count,
        theme::HISTORY_ROW_HEIGHT,
        theme::HISTORY_ROW_GAP,
    )
}

/// Scrollbar thumb `(height, top)` for a viewport of `viewport_height`
/// showing `content_height` of content scrolled by `scroll_offset_y`
/// (a GPUI scroll offset: `0` at the top, increasingly negative).
fn scrollbar_geometry(
    viewport_height: f32,
    content_height: f32,
    scroll_offset_y: f32,
) -> (f32, f32) {
    if viewport_height <= 0.0 || content_height <= viewport_height {
        return (viewport_height.max(0.0), 0.0);
    }
    let thumb_height = (viewport_height * viewport_height / content_height)
        .max(theme::SCROLLBAR_MIN_THUMB_HEIGHT)
        .min(viewport_height);
    let max_offset = content_height - viewport_height;
    let fraction = if max_offset > 0.0 {
        (-scroll_offset_y / max_offset).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let thumb_top = fraction * (viewport_height - thumb_height);
    (thumb_height, thumb_top)
}

/// In-progress drag of the Changes scrollbar thumb: the cursor's
/// absolute Y at drag start and the scrolled amount (positive pixels
/// past the top) at that moment.
#[derive(Debug, Clone, Copy)]
struct ScrollThumbDrag {
    start_y: f32,
    start_offset: f32,
}

/// Drag payload for a sidebar repository avatar: its list index at
/// drag start. The preview view carries its own drawing data.
#[derive(Debug, Clone, Copy)]
struct RepoDragPayload {
    index: usize,
}

/// Current spinner glyph for the working indicator.
fn spinner_glyph(frame: usize) -> char {
    SPINNER_FRAMES
        .get(frame % SPINNER_FRAMES.len())
        .copied()
        .unwrap_or('⠋')
}

/// Whether a delayed menu-close timer may close the menu now.
///
/// Stale timers (superseded by a newer hover enter/leave) never close,
/// and a re-hovered menu stays open.
fn should_close_menu(timer_seq: u64, current_seq: u64, hovered: bool) -> bool {
    timer_seq == current_seq && !hovered
}

/// Clamp a cursor position to a card offset that stays on screen.
///
/// Keeps a small margin from the top-left corner and leaves room for
/// a card of the given size at the right/bottom edges.
fn clamped_card_offset(
    position: Point<Pixels>,
    window_size: Size<Pixels>,
    card_width: f32,
    card_height: f32,
) -> (f32, f32) {
    const MARGIN: f32 = 8.0;
    let max_x = (f32::from(window_size.width) - card_width).max(MARGIN);
    let max_y = (f32::from(window_size.height) - card_height).max(MARGIN);
    let x = (f32::from(position.x) + 4.0).max(MARGIN).min(max_x);
    let y = (f32::from(position.y) + 4.0).max(MARGIN).min(max_y);
    (x, y)
}

/// Offset for the history context menu (master `menu_offset`,
/// generalized from the fixed 1280x800 default to the live window size).
fn menu_offset(position: Point<Pixels>, window_size: Size<Pixels>) -> (f32, f32) {
    clamped_card_offset(position, window_size, 300.0, 360.0)
}

/// Offset for the Changes statistics card.
fn stats_offset(position: Point<Pixels>, window_size: Size<Pixels>) -> (f32, f32) {
    clamped_card_offset(
        position,
        window_size,
        theme::CHANGES_STATS_CARD_WIDTH,
        theme::CHANGES_STATS_CARD_HEIGHT,
    )
}

/// A history context-menu action to run on the background executor.
#[derive(Debug, Clone)]
enum HistoryOp {
    Checkout(String),
    Reset(String),
    Revert(String),
    Branch(String, String),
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

/// Display label for a working-copy file, showing both sides of a rename.
fn file_path_label(file: &FileStatus) -> String {
    match file.old_path() {
        Some(old) => format!("{} → {}", old.display(), file.path.display()),
        None => file.path.to_string_lossy().into_owned(),
    }
}

/// Display label for a historic file, showing both sides of a rename.
fn historic_path_label(file: &HistoricFile) -> String {
    match file.old_path.as_deref() {
        Some(old) => format!("{} → {}", old.display(), file.path.display()),
        None => file.path.to_string_lossy().into_owned(),
    }
}

/// Build a mouse handler that captures owned values (indexes, paths,
/// commit ids) and forwards them to an `AppView` method on the
/// foreground thread, logging if the view is already gone.
fn entity_handler<E>(
    entity: Entity<AppView>,
    handler: impl Fn(&mut AppView, &E, &mut Window, &mut Context<AppView>) + 'static,
) -> impl Fn(&E, &mut Window, &mut App) + 'static
where
    E: 'static,
{
    let weak = entity.downgrade();
    move |event, window, app| match weak.update(app, |view, cx| handler(view, event, window, cx)) {
        Ok(()) => {}
        Err(err) => log::error!("view gone while handling event: {err:#}"),
    }
}

// ---------------------------------------------------------------------------
// Open-tab refresh selection (ported from master app/mod.rs)
// ---------------------------------------------------------------------------

/// One open tab selected for background refresh: the path and its rename
/// source path (when the change list knows one).
#[derive(Debug, Clone)]
struct TabRefresh {
    path: PathBuf,
    old_path: Option<PathBuf>,
    needs_content: bool,
}

/// Which open tabs need a background refresh after a status load.
///
/// Tabs still loading their first diff/content are skipped (their
/// in-flight tasks will finish). Otherwise a manual refresh reloads
/// every open tab, while automatic polls reload only tabs whose
/// on-disk fingerprint changed, so unchanged tabs keep their expanded
/// gaps and avoid wasted diff work. (Master logic, verbatim.)
fn open_tab_refresh_paths(state: &AppState) -> Vec<TabRefresh> {
    state
        .tabs
        .iter()
        .filter(|tab| tab.diff_loaded && tab.content_loaded)
        .filter(|tab| state.force_tab_refresh || tab.disk_changed(&state.repo_path))
        .map(|tab| {
            let old_path = state
                .files
                .iter()
                .find(|file| file.path == tab.path)
                .and_then(|file| file.old_path())
                .map(|path| path.to_path_buf());
            TabRefresh {
                path: tab.path.clone(),
                old_path,
                needs_content: !tab.is_dirty(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Root entity
// ---------------------------------------------------------------------------

/// Root view of the application window.
pub struct AppView {
    state: AppState,
    /// Commit-title single-line editor (entity owns editing state;
    /// `state.commit_title` is synced from it on every render).
    title_input: Entity<TextFieldView>,
    /// Commit-body multi-line editor (synced into `state.commit_body`).
    body_input: Entity<TextAreaView>,
    /// Stash-editor message field (synced into `state.stash_message`).
    stash_message_input: Entity<TextFieldView>,
    /// Context-menu branch-name field (synced into `state.new_branch_name`).
    branch_name_input: Entity<TextFieldView>,
    /// Repository-menu initials field. Its text is read at apply time
    /// (and for the menu's live avatar preview), never persisted.
    repo_initials_input: Entity<TextFieldView>,
    /// Repository-menu path field, prefilled with the menu target's
    /// current path and read at apply time.
    repo_path_input: Entity<TextFieldView>,
    /// Remote panel editors (remote forms + credential fields). The
    /// masked password entity's text is read at action time only.
    remote_inputs: RemoteInputs,
    /// Non-secret per-repo/remote credential preferences persisted in
    /// the repositories store (0600). Passwords never appear here.
    remote_credentials: Vec<RemoteCredentialPreference>,
    /// Saved git identity presets (name + email only), persisted in
    /// the repositories store and switched from the Remote footer.
    identity_profiles: Vec<IdentityProfile>,
    /// Per-repository remote display orders, persisted alongside the
    /// credential preferences.
    remote_orders: Vec<RemoteOrderPreference>,
    /// Per-repository sidebar avatar appearances (custom initials /
    /// palette color overrides), persisted alongside the above.
    repository_appearances: Vec<RepositoryAppearancePreference>,
    /// Focus handle of the root container, so Escape reaches the
    /// overlay-close action from any focused descendant.
    root_focus: FocusHandle,
    /// Per-row inline editors keyed by (tab path, row key). Entities
    /// persist across re-renders so caret/focus/selection survive;
    /// `DiffTab::row_contents` mirrors their text into the model.
    row_editors: HashMap<(PathBuf, RowKey), Entity<TextFieldView>>,
    /// Row editor to focus on the next render (focus needs a Window,
    /// which event-time handlers do not have).
    pending_focus: Option<Entity<TextFieldView>>,
    /// The 2-second polling loop; held so dropping it cannot cancel it.
    _poll_task: Option<Task<()>>,
    /// Repository generation, bumped on every repo switch. Background
    /// results stamped with an older generation are dropped on arrival so
    /// a slow load from the previous repository can never be applied to
    /// the new one.
    repo_gen: u64,
    /// Monotonic sequence source for load generations (see `repo_gen`).
    next_load_seq: u64,
    /// Latest issued load sequence per diff path / content path / commit
    /// details oid / historic file diff, so out-of-order completions of
    /// the same load cannot overwrite fresher results.
    diff_loads: HashMap<PathBuf, u64>,
    content_loads: HashMap<PathBuf, u64>,
    details_loads: HashMap<String, u64>,
    history_diff_loads: HashMap<(String, PathBuf), u64>,
    /// Latest issued sequence for the singleton loads (status/history/stats/stash list).
    status_load_seq: u64,
    history_load_seq: u64,
    stats_load_seq: u64,
    stash_list_load_seq: u64,
    /// Scroll handles, replaced with a fresh handle whenever the visible
    /// document changes (tab switch, commit switch, repo switch) so scroll
    /// positions never leak across documents that share a container id.
    left_scroll: ScrollHandle,
    working_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    /// Scroll handle of the Changes file list, which scrolls on its own
    /// once more than `theme::CHANGES_VISIBLE_ROWS` files are present.
    changes_scroll: ScrollHandle,
    /// Active drag of the Changes scrollbar thumb, if any.
    changes_scroll_drag: Option<ScrollThumbDrag>,
    /// Scroll handle of the History list, which scrolls on its own
    /// once more than `theme::HISTORY_VISIBLE_ROWS` commits are present.
    history_scroll: ScrollHandle,
    /// Active drag of the History scrollbar thumb, if any.
    history_scroll_drag: Option<ScrollThumbDrag>,
    /// Persisted repository-list file; `None` when no config directory
    /// could be resolved (the list then lives only for this session).
    repo_store_path: Option<PathBuf>,
    /// Scroll handle of the repositories rail list.
    repo_scroll: ScrollHandle,
    /// Scroll handle of the Remote panel content.
    remote_scroll: ScrollHandle,
    /// Scroll handle of the remote Settings popup content.
    remote_settings_scroll: ScrollHandle,
    /// Scroll handle of the profile settings popup content.
    profile_settings_scroll: ScrollHandle,
}

impl AppView {
    fn new(cx: &mut Context<Self>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let discovered_cwd = crate::git::discover_repo(&cwd)
            .ok()
            .map(|workdir| std::fs::canonicalize(&workdir).unwrap_or(workdir));
        let repo_store_path = crate::app::repository_store::config_file_path();
        let stored = match &repo_store_path {
            Some(path) => match RepositoryStore::load_from(path) {
                Ok(stored) => stored,
                Err(err) => {
                    log::error!(
                        "failed to load repositories list {}: {err:#}",
                        path.display()
                    );
                    match crate::app::repository_store::quarantine(path) {
                        Ok(backup) => log::warn!(
                            "moved unreadable repositories list aside to {}",
                            backup.display()
                        ),
                        Err(backup_err) => log::warn!(
                            "could not move unreadable repositories list aside: {backup_err:#}"
                        ),
                    }
                    None
                }
            },
            None => {
                log::warn!("no config directory available; repositories list will not persist");
                None
            }
        };
        let mut repositories: Vec<PathBuf> = Vec::new();
        if let Some(stored) = &stored {
            for entry in &stored.repositories {
                let path = PathBuf::from(entry);
                if !path.as_os_str().is_empty() && !repositories.contains(&path) {
                    repositories.push(path);
                }
            }
        }
        let stored_active = stored
            .as_ref()
            .and_then(|store| store.active.as_deref())
            .map(Path::new);
        let (repo_path, active_repository, store_changed) = resolve_startup_repository(
            discovered_cwd.clone(),
            &repositories,
            stored_active,
            |candidate| candidate.exists(),
            &cwd,
        );
        if let Some(discovered) = &discovered_cwd
            && !repositories.contains(discovered)
        {
            repositories.push(discovered.clone());
        }
        let right_panel = stored
            .as_ref()
            .map_or(RightPanel::None, |store| store.right_panel_open());
        let remote_credentials: Vec<RemoteCredentialPreference> = stored
            .as_ref()
            .map_or_else(Vec::new, |store| store.remote_credentials.clone());
        let identity_profiles: Vec<IdentityProfile> = stored
            .as_ref()
            .map_or_else(Vec::new, |store| store.identity_profiles.clone());
        let remote_orders: Vec<RemoteOrderPreference> = stored
            .as_ref()
            .map_or_else(Vec::new, |store| store.remote_orders.clone());
        let repository_appearances: Vec<RepositoryAppearancePreference> = stored
            .as_ref()
            .map_or_else(Vec::new, |store| store.repository_appearances.clone());
        log::info!("starting with repository {}", repo_path.display());
        let title_input = cx.new(|cx| TextFieldView::new(cx, "Commit title (required)..."));
        let body_input = cx.new(|cx| TextAreaView::new(cx, "Extended description (optional)..."));
        let stash_message_input = cx.new(|cx| TextFieldView::new(cx, "Message (optional)..."));
        let branch_name_input = cx.new(|cx| TextFieldView::new(cx, "New branch name..."));
        let repo_initials_input =
            cx.new(|cx| TextFieldView::new(cx, "Initials (empty = automatic)"));
        let repo_path_input = cx.new(|cx| TextFieldView::new(cx, "Repository path"));
        let remote_inputs = RemoteInputs::new(cx);
        // Standalone editors sync into the model on every edit (with a
        // root re-render so dependent affordances such as the Commit
        // button update immediately).
        cx.observe(&title_input, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().to_string();
            view.state.commit_title = text;
            cx.notify();
        })
        .detach();
        // Master title input submitted on Enter when committable.
        cx.subscribe(&title_input, |view, _emitter, event, cx| {
            if matches!(event, TextFieldEvent::Submitted) {
                view.commit_pressed(cx);
            }
        })
        .detach();
        cx.observe(&body_input, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().to_string();
            view.state.commit_body = text;
            cx.notify();
        })
        .detach();
        cx.observe(&stash_message_input, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().to_string();
            view.state.stash_message = text;
        })
        .detach();
        cx.observe(&branch_name_input, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().to_string();
            view.state.new_branch_name = text;
        })
        .detach();
        // Remote credential fields: username and SSH key path are
        // non-secret and mirror into the model; the masked password
        // entity is deliberately NOT observed (read at action time).
        cx.observe(&remote_inputs.cred_username, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().trim().to_string();
            view.state.remote.session_username = (!text.is_empty()).then_some(text);
        })
        .detach();
        cx.observe(&remote_inputs.cred_ssh_key, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().to_string();
            view.state.remote.credential_ssh_key = text;
        })
        .detach();
        // Manage Account draft fields mirror into the model on every
        // edit so the Done/Save affordance and the live avatar update
        // immediately; unchanged text (caret-only moves) skips the
        // root re-render.
        cx.observe(&remote_inputs.profile_name, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().to_string();
            if view.state.remote.profile_draft_name != text {
                view.state.remote.profile_draft_name = text;
                // First name keystroke of a brand-new account assigns
                // its random avatar color (kept stable afterwards).
                if view.state.remote.profile_draft_is_new
                    && view.state.remote.profile_draft_avatar_color_index.is_none()
                    && !view.state.remote.profile_draft_name.trim().is_empty()
                {
                    let color_index = theme::random_avatar_color_index();
                    view.state.remote.note_profile_draft_name_typed(color_index);
                }
                cx.notify();
            }
        })
        .detach();
        cx.observe(&remote_inputs.profile_email, |view, emitter, cx| {
            let text = emitter.read(cx).state().text().to_string();
            if view.state.remote.profile_draft_email != text {
                view.state.remote.profile_draft_email = text;
                cx.notify();
            }
        })
        .detach();
        let mut initial_state = AppState::new(repo_path);
        initial_state.repositories = repositories;
        initial_state.active_repository = active_repository;
        initial_state.right_panel = right_panel;
        let mut view = Self {
            state: initial_state,
            title_input,
            body_input,
            stash_message_input,
            branch_name_input,
            repo_initials_input,
            repo_path_input,
            remote_inputs,
            remote_credentials,
            identity_profiles,
            remote_orders,
            repository_appearances,
            root_focus: cx.focus_handle(),
            row_editors: HashMap::new(),
            pending_focus: None,
            _poll_task: None,
            repo_gen: 0,
            next_load_seq: 0,
            diff_loads: HashMap::new(),
            content_loads: HashMap::new(),
            details_loads: HashMap::new(),
            history_diff_loads: HashMap::new(),
            status_load_seq: 0,
            history_load_seq: 0,
            stats_load_seq: 0,
            stash_list_load_seq: 0,
            left_scroll: ScrollHandle::new(),
            working_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            changes_scroll: ScrollHandle::new(),
            changes_scroll_drag: None,
            history_scroll: ScrollHandle::new(),
            history_scroll_drag: None,
            repo_store_path,
            repo_scroll: ScrollHandle::new(),
            remote_scroll: ScrollHandle::new(),
            remote_settings_scroll: ScrollHandle::new(),
            profile_settings_scroll: ScrollHandle::new(),
        };
        if store_changed {
            view.persist_repositories(cx, false);
        }
        view.refresh_status(cx, true);
        view.load_history(cx, false);
        view.start_poll_loop(cx);
        view
    }

    /// Mark a background operation busy and schedule its delayed
    /// working indicator (revealed only if still current after the delay).
    fn begin_busy(&mut self, cx: &mut Context<Self>) {
        let seq = self.state.mark_busy();
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(WORKING_DELAY).await;
            let shown = match view.update(cx, |view, cx| {
                if view.state.show_working_if_current(seq) {
                    cx.notify();
                    true
                } else {
                    false
                }
            }) {
                Ok(shown) => shown,
                Err(err) => {
                    log::error!("view gone while showing working indicator: {err:#}");
                    false
                }
            };
            if !shown {
                return;
            }
            // Tick only while the indicator is visible for this operation;
            // the idle app no longer wakes up 8x/sec for the spinner.
            loop {
                cx.background_executor().timer(SPINNER_INTERVAL).await;
                match view.update(cx, |view, cx| {
                    if view.state.busy && view.state.busy_seq == seq && view.state.working_visible {
                        view.state.advance_spinner();
                        cx.notify();
                        true
                    } else {
                        false
                    }
                }) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(err) => {
                        log::error!("view gone while advancing spinner: {err:#}");
                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// Next load-generation sequence number (wrapping, like toast seqs).
    fn next_seq(&mut self) -> u64 {
        self.next_load_seq = self.next_load_seq.wrapping_add(1);
        self.next_load_seq
    }

    /// Claim a new diff-load generation for `path`; returns (repo_gen, seq).
    fn claim_diff_load(&mut self, path: &Path) -> (u64, u64) {
        let seq = self.next_seq();
        self.diff_loads.insert(path.to_path_buf(), seq);
        (self.repo_gen, seq)
    }

    fn diff_load_current(&self, path: &Path, generation: u64, seq: u64) -> bool {
        generation == self.repo_gen && self.diff_loads.get(path) == Some(&seq)
    }

    /// Claim a new content-load generation for `path`; returns (repo_gen, seq).
    fn claim_content_load(&mut self, path: &Path) -> (u64, u64) {
        let seq = self.next_seq();
        self.content_loads.insert(path.to_path_buf(), seq);
        (self.repo_gen, seq)
    }

    fn content_load_current(&self, path: &Path, generation: u64, seq: u64) -> bool {
        generation == self.repo_gen && self.content_loads.get(path) == Some(&seq)
    }

    /// Claim a new commit-details generation for `oid`; returns (repo_gen, seq).
    fn claim_details_load(&mut self, oid: &str) -> (u64, u64) {
        let seq = self.next_seq();
        self.details_loads.insert(oid.to_string(), seq);
        (self.repo_gen, seq)
    }

    fn details_load_current(&self, oid: &str, generation: u64, seq: u64) -> bool {
        generation == self.repo_gen && self.details_loads.get(oid) == Some(&seq)
    }

    /// Claim a new historic-diff generation; returns (repo_gen, seq).
    fn claim_history_diff_load(&mut self, oid: &str, path: &Path) -> (u64, u64) {
        let seq = self.next_seq();
        self.history_diff_loads
            .insert((oid.to_string(), path.to_path_buf()), seq);
        (self.repo_gen, seq)
    }

    fn history_diff_load_current(&self, oid: &str, path: &Path, generation: u64, seq: u64) -> bool {
        generation == self.repo_gen
            && self
                .history_diff_loads
                .get(&(oid.to_string(), path.to_path_buf()))
                == Some(&seq)
    }

    fn show_toast(
        &mut self,
        text: String,
        kind: ToastKind,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        let seq = self.state.set_toast(text, kind);
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(duration).await;
            match view.update(cx, |view, cx| {
                view.state.dismiss_expired(seq);
                cx.notify();
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while expiring toast: {err:#}"),
            }
        })
        .detach();
        cx.notify();
    }

    fn show_error(&mut self, text: String, cx: &mut Context<Self>) {
        log::warn!("toast error: {text}");
        self.show_toast(text, ToastKind::Error, ERROR_TOAST_DURATION, cx);
    }

    /// Show a completed-operation toast that disappears on its own.
    fn show_success(&mut self, text: String, cx: &mut Context<Self>) {
        self.show_toast(text, ToastKind::Success, INFO_TOAST_DURATION, cx);
    }

    /// Show a guidance toast that disappears on its own.
    fn show_info(&mut self, text: String, cx: &mut Context<Self>) {
        self.show_toast(text, ToastKind::Info, INFO_TOAST_DURATION, cx);
    }

    /// Ask a modal confirmation via GPUI's native prompt machinery and
    /// run `on_answer` with the chosen button index on the foreground
    /// thread. The first answer is always "Cancel" (index 0), which the
    /// themed prompt builder also maps Escape to.
    #[allow(clippy::too_many_arguments)] // mirrors Window::prompt's own parameter list
    fn prompt_confirm<F>(
        &mut self,
        window: &mut Window,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[&str],
        cx: &mut Context<Self>,
        on_answer: F,
    ) where
        F: FnOnce(&mut Self, usize, &mut Context<Self>) + 'static,
    {
        let receiver = window.prompt(level, message, detail, answers, cx);
        cx.spawn(async move |view, cx| {
            let answer = match receiver.await {
                Ok(index) => index,
                Err(_) => {
                    log::debug!("confirmation prompt closed without an answer");
                    return;
                }
            };
            match view.update(cx, |view, cx| on_answer(view, answer, cx)) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying prompt answer: {err:#}"),
            }
        })
        .detach();
    }

    /// Run a blocking git job on the background executor and apply its
    /// result on the foreground thread. The job returns `Err(String)`
    /// already formatted for display; the apply closure matches the
    /// result explicitly (success side effects, error toasts, busy
    /// clearing) exactly like the master finish handlers.
    fn spawn_bg<T, Job, Apply>(&mut self, cx: &mut Context<Self>, job: Job, apply: Apply)
    where
        T: Send + 'static,
        Job: FnOnce() -> Result<T, String> + Send + 'static,
        Apply: FnOnce(&mut Self, Result<T, String>, &mut Context<Self>) + 'static,
    {
        let background = cx.background_spawn(async move { job() });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| apply(view, result, cx)) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying background result: {err:#}"),
            }
        })
        .detach();
    }

    /// Clear the branch-name editor entity and its model string.
    fn clear_branch_input(&mut self, cx: &mut Context<Self>) {
        self.branch_name_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.state.new_branch_name.clear();
    }

    /// Clear the stash-message editor entity and its model string.
    fn clear_stash_message_input(&mut self, cx: &mut Context<Self>) {
        self.stash_message_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.state.stash_message.clear();
    }

    // -- Repository list -----------------------------------------------------

    /// Save the repository list model to the persisted store. Failures
    /// are logged and (when `report_errors`) shown as a toast; the
    /// in-memory list keeps working either way.
    fn persist_repositories(&mut self, cx: &mut Context<Self>, report_errors: bool) {
        let Some(path) = self.repo_store_path.clone() else {
            return;
        };
        let mut skipped_non_utf8 = false;
        let repositories: Vec<String> = self
            .state
            .repositories
            .iter()
            .filter_map(|repo| match repo.to_str() {
                Some(text) => Some(text.to_string()),
                None => {
                    skipped_non_utf8 = true;
                    None
                }
            })
            .collect();
        if skipped_non_utf8 {
            log::warn!("a repository path is not valid UTF-8 and will not persist across restarts");
        }
        let store = RepositoryStore {
            version: crate::app::repository_store::STORE_VERSION,
            right_panel: self.state.right_panel.as_str().to_string(),
            active: self
                .state
                .active_repository
                .as_ref()
                .and_then(|repo| repo.to_str())
                .map(str::to_string),
            repositories,
            remote_credentials: self.remote_credentials.clone(),
            identity_profiles: self.identity_profiles.clone(),
            remote_orders: self.remote_orders.clone(),
            repository_appearances: self.repository_appearances.clone(),
        };
        match RepositoryStore::save_to(&path, &store) {
            Ok(()) => {}
            Err(err) => {
                log::warn!(
                    "failed to save repositories list {}: {err:#}",
                    path.display()
                );
                if report_errors {
                    self.show_error(format!("Could not save the repositories list: {err:#}"), cx);
                }
            }
        }
    }

    /// Reset every per-repository session value (tabs, caches, history,
    /// editors keyed by row, scroll positions) and invalidate in-flight
    /// loads from the outgoing repository. The repository list model
    /// itself (`repositories`, `active_repository`, sidebar visibility)
    /// is preserved; `repo_path` is left to the caller.
    fn reset_repository_session(&mut self) {
        self.repo_gen = self.repo_gen.wrapping_add(1);
        self.diff_loads.clear();
        self.content_loads.clear();
        self.details_loads.clear();
        self.history_diff_loads.clear();
        self.left_scroll = ScrollHandle::new();
        self.working_scroll = ScrollHandle::new();
        self.detail_scroll = ScrollHandle::new();
        self.remote_scroll = ScrollHandle::new();
        self.remote_settings_scroll = ScrollHandle::new();
        self.profile_settings_scroll = ScrollHandle::new();
        self.changes_scroll = ScrollHandle::new();
        self.changes_scroll_drag = None;
        self.history_scroll = ScrollHandle::new();
        self.history_scroll_drag = None;
        self.row_editors.clear();
        self.pending_focus = None;
        let state = &mut self.state;
        state.repo_error = None;
        state.repo_info = None;
        state.template_prefilled = false;
        state.amending = false;
        state.sign_off = false;
        state.sign_commit = None;
        state.clear_busy();
        state.files.clear();
        state.tabs.clear();
        state.active_tab = None;
        state.diff_cache.clear();
        state.history.clear();
        state.history_cache.clear();
        state.history_tabs.clear();
        state.show_working_copy();
        state.clear_toast();
        state.commit_options_open = false;
        state.history_context_menu = None;
        state.repo_context_menu = None;
        state.new_branch_name.clear();
        state.stash_editor_open = false;
        state.stash_message.clear();
        state.stash_list_open = false;
        state.stash_list_loading = false;
        state.stash_list.clear();
        state.force_tab_refresh = false;
        state.invalidate_changes_stats();
        state.changes_stats_loading = false;
        state.hide_changes_stats();
        // Remote session (including any session password) never
        // crosses a repository switch; the editor entities are reset
        // by the activation path below.
        state.remote.reset_for_repo_switch();
    }

    /// Switch the session to a repository that is (or becomes) part of
    /// the sidebar list: reset the session, persist the list with the
    /// new active entry, and reload status and history.
    fn activate_repository(&mut self, workdir: PathBuf, cx: &mut Context<Self>) {
        log::info!("switching repository to {}", workdir.display());
        self.state.add_repository(workdir.clone());
        self.reset_repository_session();
        self.state.repo_path = workdir;
        self.set_commit_inputs("", "", cx);
        self.clear_branch_input(cx);
        self.clear_stash_message_input(cx);
        self.reset_remote_inputs(cx);
        cx.notify();
        self.persist_repositories(cx, true);
        self.refresh_status(cx, true);
        self.load_history(cx, false);
    }

    /// Activate a freshly picked repository, canonicalizing the path
    /// so symlink spellings of a listed repository dedupe instead of
    /// creating a second entry. Picking the visible repository is a
    /// no-op beyond ensuring it is listed.
    fn activate_added_repository(&mut self, workdir: PathBuf, cx: &mut Context<Self>) {
        let canonical = std::fs::canonicalize(&workdir).unwrap_or(workdir);
        if canonical == self.state.repo_path {
            self.state.add_repository(canonical);
            self.persist_repositories(cx, true);
            cx.notify();
            return;
        }
        self.activate_repository(canonical, cx);
    }

    /// Sidebar avatar mouse-down: a genuine new click gesture, so any
    /// pending drag-drop click suppression expires here.
    fn repository_avatar_pressed(&mut self) {
        self.state.suppress_repo_avatar_click = false;
    }

    /// Sidebar drag drop onto the avatar at `to`: reorder the list to
    /// match, persist the new order, and suppress the click that the
    /// drag-ending mouse-up would otherwise fire on the avatar.
    fn repository_dropped(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        self.state.suppress_repo_avatar_click = true;
        if self.state.move_repository(from, to) {
            self.persist_repositories(cx, true);
        }
        cx.notify();
    }

    /// Sidebar avatar click: switch to the clicked repository, with
    /// the busy guard and an unsaved-work confirmation shared with the
    /// folder picker flow.
    fn request_repository_switch(
        &mut self,
        target: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.suppress_repo_avatar_click {
            // The mouse-up ending a drag drop reached this avatar as a
            // click; the drop already handled the gesture.
            self.state.suppress_repo_avatar_click = false;
            return;
        }
        if target == self.state.repo_path {
            self.state.active_repository = Some(target);
            cx.notify();
            return;
        }
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before switching repositories."
                    .to_string(),
                cx,
            );
            return;
        }
        if self.state.has_unsaved_work() {
            self.prompt_confirm(
                window,
                PromptLevel::Warning,
                "Switch repository?",
                Some(
                    "Unsaved inline edits and the current commit draft will be discarded. \
                     Staged changes inside the repository will not be changed.",
                ),
                &["Cancel", "Switch"],
                cx,
                move |view, answer, cx| {
                    if answer == 1 {
                        view.activate_repository(target, cx);
                    }
                },
            );
            return;
        }
        self.activate_repository(target, cx);
    }

    /// Sidebar avatar right-click: confirm, then remove the repository
    /// from the list (never its files). Removing the showing
    /// repository activates the fallback entry, or leaves the empty
    /// state when the list becomes empty.
    fn remove_repository_requested(
        &mut self,
        target: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before removing repositories."
                    .to_string(),
                cx,
            );
            return;
        }
        let name = repo_folder_name(&target);
        let detail = format!(
            "{} will be removed from the repositories list. Its files on disk will not be changed.",
            target.display()
        );
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            &format!("Remove \"{name}\" from the repositories list?"),
            Some(&detail),
            &["Cancel", "Remove"],
            cx,
            move |view, answer, cx| {
                if answer != 1 {
                    return;
                }
                let was_showing = view.state.repo_path == target
                    || view.state.active_repository.as_deref() == Some(target.as_path());
                let fallback = view.state.remove_repository(&target);
                view.repository_appearances
                    .retain(|pref| pref.repo != target.to_string_lossy());
                match (was_showing, fallback) {
                    (true, Some(next)) => view.activate_repository(next, cx),
                    (true, None) => {
                        view.reset_repository_session();
                        view.state.repo_path = PathBuf::new();
                        view.state.active_repository = None;
                        view.state.repo_error = Some(
                            "No repository is selected. Use the + button in the \
                             repositories sidebar to add one."
                                .to_string(),
                        );
                        view.set_commit_inputs("", "", cx);
                        view.clear_branch_input(cx);
                        view.clear_stash_message_input(cx);
                        view.reset_remote_inputs(cx);
                        view.persist_repositories(cx, true);
                        cx.notify();
                    }
                    _ => {
                        view.persist_repositories(cx, true);
                        cx.notify();
                    }
                }
            },
        );
    }

    // -- Repository sidebar menu -------------------------------------------

    /// Saved appearance override for `repo`, if any.
    fn repository_appearance(&self, repo: &Path) -> Option<&RepositoryAppearancePreference> {
        let key = repo.to_string_lossy().into_owned();
        self.repository_appearances
            .iter()
            .find(|pref| pref.repo == key)
    }

    /// Set the custom initials override for `repo` (`None` clears it
    /// back to the automatic folder-derived monogram) and persist.
    /// Entries left with neither override are dropped.
    fn set_repository_initials(
        &mut self,
        repo: &Path,
        initials: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.upsert_repository_appearance(repo, Some(initials), None, cx);
    }

    /// Set the palette color override for `repo` (`None` clears it
    /// back to the stable path hash) and persist.
    fn set_repository_color_index(
        &mut self,
        repo: &Path,
        color_index: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.upsert_repository_appearance(repo, None, Some(color_index), cx);
    }

    fn upsert_repository_appearance(
        &mut self,
        repo: &Path,
        initials: Option<Option<String>>,
        color_index: Option<Option<usize>>,
        cx: &mut Context<Self>,
    ) {
        let key = repo.to_string_lossy().into_owned();
        if !self
            .repository_appearances
            .iter()
            .any(|pref| pref.repo == key)
        {
            self.repository_appearances
                .push(RepositoryAppearancePreference {
                    repo: key.clone(),
                    initials: None,
                    color_index: None,
                });
        }
        let Some(entry) = self
            .repository_appearances
            .iter_mut()
            .find(|pref| pref.repo == key)
        else {
            return;
        };
        if let Some(value) = initials {
            entry.initials = value;
        }
        if let Some(value) = color_index {
            entry.color_index = value;
        }
        self.repository_appearances
            .retain(|pref| pref.initials.is_some() || pref.color_index.is_some());
        self.persist_repositories(cx, true);
    }

    /// Move every per-repository preference keyed by `old` to `new`
    /// (used when a sidebar entry's path is edited). Persistence is
    /// the caller's job.
    fn rekey_repository_preferences(&mut self, old: &Path, new: &Path) {
        let old_key = old.to_string_lossy().into_owned();
        let new_key = new.to_string_lossy().into_owned();
        for cred in &mut self.remote_credentials {
            if cred.repo == old_key {
                cred.repo = new_key.clone();
            }
        }
        for order in &mut self.remote_orders {
            if order.repo == old_key {
                order.repo = new_key.clone();
            }
        }
        for appearance in &mut self.repository_appearances {
            if appearance.repo == old_key {
                appearance.repo = new_key.clone();
            }
        }
    }

    /// Sidebar avatar right-click: open the appearance/path menu for
    /// this repository at the cursor, with the initials field showing
    /// the current override (blank for automatic) and the path field
    /// showing its current workdir.
    fn open_repository_menu_at(
        &mut self,
        target: PathBuf,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let initials = self
            .repository_appearance(&target)
            .and_then(|pref| pref.initials.clone())
            .unwrap_or_default();
        self.repo_initials_input
            .update(cx, |input, cx| input.set_text(&initials, cx));
        self.repo_path_input.update(cx, |input, cx| {
            input.set_text(&target.to_string_lossy(), cx)
        });
        self.state.open_repository_menu(target, position);
        self.pending_focus = Some(self.repo_initials_input.clone());
        cx.notify();
    }

    fn close_repository_menu_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.close_repository_menu();
        cx.notify();
    }

    /// Menu "Apply initials": validate the field and store or clear
    /// the override. The menu stays open on both success and error.
    fn apply_repository_initials(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.state.repo_context_menu.clone() else {
            return;
        };
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before editing repositories.".to_string(),
                cx,
            );
            return;
        }
        let text = self.repo_initials_input.read(cx).state().text().to_string();
        match crate::app::state::validate_repository_initials(&text) {
            Ok(initials) => {
                self.set_repository_initials(&menu.repo, initials, cx);
                self.show_success("Repository initials updated.".to_string(), cx);
                cx.notify();
            }
            Err(message) => self.show_error(message.to_string(), cx),
        }
    }

    /// Menu color swatch click: store the palette override (or clear
    /// it for "Auto") immediately; the menu stays open.
    fn set_repository_color(&mut self, color_index: Option<usize>, cx: &mut Context<Self>) {
        let Some(menu) = self.state.repo_context_menu.clone() else {
            return;
        };
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before editing repositories.".to_string(),
                cx,
            );
            return;
        }
        self.set_repository_color_index(&menu.repo, color_index, cx);
        cx.notify();
    }

    /// Menu "Apply path": take the path field text as the candidate.
    fn apply_repository_path_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.state.repo_context_menu.clone() else {
            return;
        };
        let text = self.repo_path_input.read(cx).state().text().to_string();
        self.apply_repository_path_change(menu.repo, PathBuf::from(text.trim()), window, cx);
    }

    /// Menu "Browse...": native folder picker (same pattern as the
    /// Open repo picker), then the shared path-change validation.
    /// The pick is dropped when the repository was switched or the
    /// entry removed while the picker was open.
    fn browse_repository_path_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.state.repo_context_menu.clone() else {
            return;
        };
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before changing repository paths."
                    .to_string(),
                cx,
            );
            return;
        }
        let target = menu.repo.clone();
        let generation = self.repo_gen;
        let window_handle = crate::app::remote_panel::window_handle_of(window);
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select repository folder".into()),
        });
        cx.spawn(async move |view, cx| {
            let picked = match receiver.await {
                Ok(result) => result,
                Err(_) => {
                    log::error!("repository path picker channel closed unexpectedly");
                    return;
                }
            };
            match picked {
                Ok(Some(paths)) => {
                    let Some(picked) = paths.into_iter().next() else {
                        log::info!("repository path picker cancelled by user");
                        return;
                    };
                    match window_handle {
                        Some(handle) => {
                            // Update through the window handle directly so the
                            // root entity is only leased once while applying.
                            let applied = handle.update(cx, move |view, window, cx| {
                                if generation != view.repo_gen
                                    || !view.state.repositories.contains(&target)
                                {
                                    return;
                                }
                                view.apply_repository_path_change(target, picked, window, cx);
                            });
                            if applied.is_err() {
                                log::warn!("repository path picker window is gone");
                            }
                        }
                        None => {
                            log::warn!("repository path picker has no window to apply from");
                        }
                    }
                }
                Ok(None) => log::info!("repository path picker cancelled by user"),
                Err(err) => {
                    match view.update(cx, |view, cx| {
                        view.show_error(format!("Open failed: {err:#}"), cx);
                    }) {
                        Ok(()) => {}
                        Err(err) => log::error!("view gone after repository path pick: {err:#}"),
                    }
                }
            }
        })
        .detach();
    }

    /// Validate a sidebar path edit and apply it: the candidate must
    /// exist, resolve to a git workdir, and not duplicate another
    /// listed repository. Editing the showing repository resets its
    /// session (with the usual unsaved-work confirmation).
    fn apply_repository_path_change(
        &mut self,
        target: PathBuf,
        entered: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before changing repository paths."
                    .to_string(),
                cx,
            );
            return;
        }
        if entered.as_os_str().is_empty() {
            self.show_error("Enter a repository path first.".to_string(), cx);
            return;
        }
        if !self.state.repositories.contains(&target) {
            self.state.close_repository_menu();
            return;
        }
        let canonical = match std::fs::canonicalize(&entered) {
            Ok(path) => path,
            Err(err) => {
                self.show_error(
                    format!(
                        "{} does not exist or cannot be accessed: {err}",
                        entered.display()
                    ),
                    cx,
                );
                return;
            }
        };
        let discovered = match crate::git::discover_repo(&canonical) {
            Ok(workdir) => workdir,
            Err(err) => {
                self.show_error(format!("{err:#}"), cx);
                return;
            }
        };
        let workdir = std::fs::canonicalize(&discovered).unwrap_or(discovered);
        if workdir == target {
            self.state.close_repository_menu();
            cx.notify();
            return;
        }
        if self.state.repositories.contains(&workdir) {
            self.show_error(
                "That repository is already in the repositories list.".to_string(),
                cx,
            );
            return;
        }
        let was_session = self.state.repo_path == target;
        if was_session && self.state.has_unsaved_work() {
            self.state.close_repository_menu();
            let old_path = target.clone();
            let new_path = workdir.clone();
            self.prompt_confirm(
                window,
                PromptLevel::Warning,
                "Change repository path?",
                Some(
                    "Unsaved inline edits and the current commit draft will be discarded. \
                     Staged changes inside the repository will not be changed.",
                ),
                &["Cancel", "Change path"],
                cx,
                move |view, answer, cx| {
                    if answer == 1 {
                        view.finish_repository_path_change(old_path, new_path, cx);
                    }
                },
            );
            return;
        }
        self.finish_repository_path_change(target, workdir, cx);
    }

    /// Apply a validated sidebar path edit: replace the entry in
    /// place, re-key its saved preferences, and reload the session
    /// when the edited repository is the one showing.
    fn finish_repository_path_change(
        &mut self,
        old: PathBuf,
        new: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let was_session = self.state.repo_path == old;
        if !self.state.replace_repository_path(&old, new.clone()) {
            return;
        }
        self.rekey_repository_preferences(&old, &new);
        self.state.close_repository_menu();
        if was_session {
            self.activate_repository(new.clone(), cx);
        } else {
            self.persist_repositories(cx, true);
        }
        self.show_success(format!("Repository path updated to {}.", new.display()), cx);
        cx.notify();
    }

    // -- Status ------------------------------------------------------------

    /// Load working-copy status on the background executor. Manual
    /// refreshes mark busy (and force open tabs to reload); silent polls
    /// never mark busy so buttons do not flicker. Skipped while busy.
    fn refresh_status(&mut self, cx: &mut Context<Self>, manual: bool) {
        if self.state.busy {
            log::debug!("status refresh skipped while busy");
            return;
        }
        if manual {
            self.state.clear_toast();
            self.state.force_tab_refresh = true;
            self.begin_busy(cx);
        }
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        let seq = self.next_seq();
        self.status_load_seq = seq;
        // Fetch the configured commit template once per repository
        // session (until applied), so polls stay cheap afterwards.
        let want_template = !self.state.template_prefilled
            && self.state.commit_title.trim().is_empty()
            && self.state.commit_body.trim().is_empty();
        // The Remote snapshot (remotes + sync graph from local refs
        // only, never the network) rides along while its panel is
        // open, so ahead/behind stays fresh on the poll cadence.
        let want_remote = self.state.right_panel == RightPanel::Remote;
        let remote_selected = self.state.remote.selected_remote.clone();
        let background = cx.background_spawn(async move {
            match crate::git::load_status(&repo_path) {
                Ok(files) => {
                    let info = crate::git::load_repo_info(&repo_path).ok();
                    let template = if want_template {
                        match crate::git::load_commit_template(&repo_path) {
                            Ok(template) => template,
                            Err(err) => {
                                log::debug!("commit template not loaded: {err:#}");
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let remote = if want_remote {
                        match crate::git::remote_snapshot(&repo_path, remote_selected.as_deref()) {
                            Ok(snapshot) => Some(snapshot),
                            Err(err) => {
                                log::debug!(
                                    "remote snapshot not loaded: {}",
                                    crate::git::redact_text(&format!("{err:#}"), &[])
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    Ok((files, info, template, want_template, remote))
                }
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
                // Drop superseded loads (a newer poll/manual refresh or a
                // repo switch happened while this one was in flight).
                if generation != view.repo_gen || seq != view.status_load_seq {
                    return;
                }
                match result {
                    Ok((files, info, template, template_attempted, remote)) => {
                        view.state.repo_error = None;
                        if let Some(snapshot) = remote {
                            view.state.remote.apply_snapshot(snapshot);
                            // Re-apply the saved per-repository remote
                            // display order so polls never undo a
                            // reorder made in the Settings popup.
                            let repo_key = view.state.repo_path.to_string_lossy().into_owned();
                            let ordered_names = view
                                .remote_orders
                                .iter()
                                .find(|order| order.repo == repo_key)
                                .map_or_else(Vec::new, |order| order.names.clone());
                            reorder_remotes(&mut view.state.remote.remotes, &ordered_names);
                        }
                        if let Some(info) = info {
                            view.state.repo_info = Some(info);
                        }
                        if template_attempted {
                            view.state.template_prefilled = true;
                            if let Some(template) = template
                                && view.state.commit_title.trim().is_empty()
                                && view.state.commit_body.trim().is_empty()
                            {
                                let (title, body) = crate::git::split_title_body(&template);
                                if !title.is_empty() {
                                    view.title_input
                                        .update(cx, |input, cx| input.set_text(&title, cx));
                                    view.body_input
                                        .update(cx, |input, cx| input.set_text(&body, cx));
                                    view.state.commit_title = title;
                                    view.state.commit_body = body;
                                }
                            }
                        }
                        if manual {
                            view.state.clear_busy();
                        }
                        if files != view.state.files {
                            view.state.invalidate_changes_stats();
                            // A visible statistics card stays fresh instead
                            // of falling back to its loading placeholder.
                            if view.state.changes_stats_visible {
                                view.load_stats(cx);
                            }
                        }
                        view.state.files = files;
                        view.state.prune_cache();
                        view.state.prune_tabs();
                        let refresh = open_tab_refresh_paths(&view.state);
                        view.state.force_tab_refresh = false;
                        for tab in &refresh {
                            view.state.diff_cache.remove(&tab.path);
                            log::debug!("queueing diff refresh for {}", tab.path.display());
                        }
                        let refreshes: Vec<(PathBuf, Option<PathBuf>, bool)> = refresh
                            .into_iter()
                            .map(|tab| (tab.path, tab.old_path, tab.needs_content))
                            .collect();
                        for (path, old_path, needs_content) in refreshes {
                            view.load_diff(path.clone(), old_path, cx);
                            if needs_content {
                                view.load_content(path, cx);
                            }
                        }
                        cx.notify();
                    }
                    Err(message) => {
                        view.state.force_tab_refresh = false;
                        if manual {
                            view.state.clear_busy();
                            view.show_error(message.clone(), cx);
                        } else {
                            // Silent polls must never toast: a missing/broken
                            // repository would otherwise spam an error every
                            // poll interval. The empty state shows repo_error.
                            log::debug!("status poll failed: {message}");
                        }
                        view.state.repo_error = Some(message);
                    }
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying status: {err:#}"),
            }
        })
        .detach();
    }

    /// Poll the repository every 2 seconds (cheap `git status`). Spinner
    /// animation and tooltips no longer ride this loop: the spinner ticks
    /// only while visible (see `begin_busy`) and tooltips are native GPUI.
    fn start_poll_loop(&mut self, cx: &mut Context<Self>) {
        self._poll_task = Some(cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                match view.update(cx, |view, cx| {
                    view.refresh_status(cx, false);
                }) {
                    Ok(()) => {}
                    Err(err) => {
                        log::error!("view gone, stopping polling loop: {err:#}");
                        break;
                    }
                }
            }
        }));
    }

    // -- Diff loads ----------------------------------------------------------

    /// Load one working-copy diff on the background executor.
    fn load_diff(&mut self, path: PathBuf, old_path: Option<PathBuf>, cx: &mut Context<Self>) {
        let repo_path = self.state.repo_path.clone();
        let msg_path = path.clone();
        let mode = self
            .state
            .tabs
            .iter()
            .find(|tab| tab.path == path)
            .map(|tab| tab.diff_mode)
            .unwrap_or(self.state.diff_mode);
        let (generation, seq) = self.claim_diff_load(&path);
        let background = cx.background_spawn(async move {
            match crate::git::load_diff_with_mode(&repo_path, old_path.as_deref(), &path, mode) {
                Ok(lines) => Ok(lines),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
                view.apply_diff_loaded(&msg_path, generation, seq, mode, result, cx);
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying diff: {err:#}"),
            }
        })
        .detach();
    }

    fn apply_diff_loaded(
        &mut self,
        path: &Path,
        generation: u64,
        seq: u64,
        mode: crate::git::DiffMode,
        result: Result<Vec<DiffLine>, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.diff_load_current(path, generation, seq) {
            log::debug!("dropping stale diff load for {}", path.display());
            return;
        }
        match result {
            Ok(lines) => {
                self.state
                    .diff_cache
                    .insert(path.to_path_buf(), lines.clone());
                if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
                    && let Some(tab) = self.state.tabs.get_mut(tab_index)
                {
                    tab.diff_lines = lines;
                    tab.diff_mode = mode;
                    tab.diff_loaded = true;
                    if tab.is_dirty() {
                        // Never shift anchors under unsaved edits.
                        tab.stale_model = true;
                    } else if tab.content_loaded && tab.content_error.is_none() {
                        tab.rebuild_model();
                    }
                }
                self.sync_row_editors(path, cx, false);
            }
            Err(message) => {
                // Only surface the error when the tab is still open.
                let tab_open = match self.state.find_tab(&path.to_path_buf()) {
                    Some(tab_index) => {
                        if let Some(tab) = self.state.tabs.get_mut(tab_index) {
                            tab.diff_loaded = true;
                        }
                        true
                    }
                    None => false,
                };
                if tab_open {
                    self.show_error(format!("diff failed: {message}"), cx);
                }
            }
        }
        cx.notify();
    }

    /// Load one file's workdir content on the background executor
    /// (capped by `MAX_FILE_BYTES` in the git layer).
    fn load_content(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let repo_path = self.state.repo_path.clone();
        let msg_path = path.clone();
        let (generation, seq) = self.claim_content_load(&path);
        self.spawn_bg(
            cx,
            move || {
                // Fingerprint captured before the read, inside the job: if
                // the file changes during the read, the fingerprint is the
                // older one and the next poll reloads (safe direction).
                // Snapshotting at apply time could mask a missed edit.
                let fingerprint = std::fs::metadata(repo_path.join(&path))
                    .ok()
                    .and_then(|m| m.modified().ok().map(|mtime| (mtime, m.len())));
                let loaded =
                    crate::git::load_text_content(&repo_path, &path).map_err(|e| format!("{e:#}"));
                Ok((loaded, fingerprint))
            },
            move |view, result, cx| {
                view.apply_content_loaded(&msg_path, generation, seq, result, cx)
            },
        );
    }

    fn apply_content_loaded(
        &mut self,
        path: &Path,
        generation: u64,
        seq: u64,
        result: ContentLoadResult,
        cx: &mut Context<Self>,
    ) {
        if !self.content_load_current(path, generation, seq) {
            log::debug!("dropping stale content load for {}", path.display());
            return;
        }
        // Path-based lookup: tab indexes may have shifted while loading.
        let tab_index = self.state.find_tab(&path.to_path_buf());
        let repo_path = self.state.repo_path.clone();
        let (result, fingerprint) = match result {
            Ok(pair) => pair,
            Err(message) => (Err(message), None),
        };
        match result {
            Ok(content) => {
                if let Some(tab) = tab_index.and_then(|i| self.state.tabs.get_mut(i)) {
                    if tab.is_dirty() {
                        // A load queued while clean raced unsaved edits:
                        // keep the editing base and flag the model stale
                        // instead of shifting anchors under the user.
                        if tab.diff_loaded {
                            tab.stale_model = true;
                        }
                    } else {
                        let (lines, final_newline) = crate::git::split_content_lines(&content);
                        tab.base_lines = lines;
                        tab.final_newline = final_newline;
                        tab.content_loaded = true;
                        tab.content_error = None;
                        match fingerprint {
                            Some((mtime, size)) => {
                                tab.disk_mtime = Some(mtime);
                                tab.disk_size = size;
                            }
                            None => tab.snapshot_disk_state(&repo_path),
                        }
                        if tab.diff_loaded {
                            tab.rebuild_model();
                        }
                    }
                }
            }
            Err(message) => {
                // Expected read-only cases (binary, too large, unreadable)
                // are explained by the tab status line, so keep them out
                // of the global error banner. Dirty tabs keep their
                // editing base; only flag staleness.
                if let Some(tab) = tab_index.and_then(|i| self.state.tabs.get_mut(i)) {
                    if tab.is_dirty() {
                        if tab.diff_loaded {
                            tab.stale_model = true;
                        }
                    } else {
                        tab.content_loaded = true;
                        tab.content_error = Some(message);
                        match fingerprint {
                            Some((mtime, size)) => {
                                tab.disk_mtime = Some(mtime);
                                tab.disk_size = size;
                            }
                            None => tab.snapshot_disk_state(&repo_path),
                        }
                    }
                }
            }
        }
        self.sync_row_editors(path, cx, false);
        cx.notify();
    }

    /// Open (or activate) the diff tab for a changed file.
    fn open_file(&mut self, file: FileStatus, cx: &mut Context<Self>) {
        self.state.show_working_copy();
        // Capture identity, not a list index: a poll landing between
        // render and click dispatch must never open the wrong file.
        let path = file.path.clone();
        let old_path = file.old_path().map(|p| p.to_path_buf());
        if let Some(tab_index) = self.state.find_tab(&path) {
            self.state.active_tab = Some(tab_index);
            self.working_scroll = ScrollHandle::new();
            cx.notify();
            return;
        }
        self.working_scroll = ScrollHandle::new();
        let mut tab = DiffTab::new(path.clone());
        if let Some(cached) = self.state.diff_cache.get(&path) {
            tab.diff_lines = cached.clone();
            tab.diff_loaded = true;
        }
        self.state.tabs.push(tab);
        self.state.active_tab = Some(self.state.tabs.len().saturating_sub(1));
        // Always (re)validate diff and content in the background so an
        // external edit cannot leave a stale tab on screen. The content
        // task snapshots the disk fingerprint on arrival, which keeps
        // later polls quiet when unchanged.
        self.load_diff(path.clone(), old_path, cx);
        self.load_content(path, cx);
        cx.notify();
    }

    fn toggle_diff_gap(&mut self, path: &Path, gap_index: usize, cx: &mut Context<Self>) {
        let tab_index = self.state.find_tab(&path.to_path_buf());
        if let Some(tab) = tab_index.and_then(|i| self.state.tabs.get_mut(i))
            && !tab.expanded_gaps.remove(&gap_index)
        {
            tab.expanded_gaps.insert(gap_index);
        }
        self.sync_row_editors(path, cx, false);
        cx.notify();
    }

    fn expand_all_gaps(&mut self, path: &Path, cx: &mut Context<Self>) {
        let tab_index = self.state.find_tab(&path.to_path_buf());
        if let Some(tab) = tab_index.and_then(|i| self.state.tabs.get_mut(i)) {
            // Count gaps against a fully collapsed layout so already
            // expanded gaps are included in the total (master counts
            // inline-editor gaps).
            tab.expanded_gaps.clear();
            let count = build_inline_items(tab)
                .iter()
                .filter(|i| matches!(i, InlineItem::Gap { .. }))
                .count();
            tab.expanded_gaps = (0..count).collect();
        }
        self.sync_row_editors(path, cx, false);
        cx.notify();
    }

    fn collapse_all_gaps(&mut self, path: &Path, cx: &mut Context<Self>) {
        let tab_index = self.state.find_tab(&path.to_path_buf());
        if let Some(tab) = tab_index.and_then(|i| self.state.tabs.get_mut(i)) {
            tab.expanded_gaps.clear();
        }
        self.sync_row_editors(path, cx, false);
        cx.notify();
    }

    fn select_tab(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(index) = self.state.find_tab(&path.to_path_buf()) {
            if self.state.active_tab != Some(index) {
                self.working_scroll = ScrollHandle::new();
            }
            self.state.show_working_copy();
            self.state.active_tab = Some(index);
            cx.notify();
        }
    }

    fn close_tab(&mut self, path: &Path, cx: &mut Context<Self>) {
        let index = match self.state.find_tab(&path.to_path_buf()) {
            Some(index) => index,
            None => return,
        };
        if index < self.state.tabs.len() {
            let closed_path = self.state.tabs[index].path.clone();
            self.row_editors.retain(|(p, _), _| p != &closed_path);
            self.pending_focus = None;
            self.state.tabs.remove(index);
            self.state.active_tab = match self.state.active_tab {
                Some(active) if active == index => {
                    if self.state.tabs.is_empty() {
                        None
                    } else {
                        Some(index.min(self.state.tabs.len().saturating_sub(1)))
                    }
                }
                Some(active) if active > index => Some(active.saturating_sub(1)),
                other => other,
            };
            cx.notify();
        }
    }

    // -- History -------------------------------------------------------------

    fn load_history(&mut self, cx: &mut Context<Self>, mark_busy: bool) {
        if mark_busy && self.state.busy {
            log::debug!("history load skipped while busy");
            return;
        }
        if mark_busy {
            self.begin_busy(cx);
        }
        let repo_path = self.state.repo_path.clone();
        let limit = self.state.history_limit;
        let generation = self.repo_gen;
        let seq = self.next_seq();
        self.history_load_seq = seq;
        let background = cx.background_spawn(async move {
            match crate::git::load_history(&repo_path, limit) {
                Ok(commits) => Ok(commits),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
                if generation != view.repo_gen || seq != view.history_load_seq {
                    return;
                }
                match result {
                    Ok(commits) => {
                        if mark_busy {
                            view.state.clear_busy();
                        }
                        view.state.history = commits;
                        cx.notify();
                    }
                    Err(message) => {
                        if mark_busy {
                            view.state.clear_busy();
                        }
                        view.show_error(message, cx);
                    }
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying history: {err:#}"),
            }
        })
        .detach();
    }

    fn refresh_history(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.clear_toast();
        self.load_history(cx, true);
    }

    fn load_more_history(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.history_limit = self
            .state
            .history_limit
            .saturating_add(crate::git::history::HISTORY_PAGE_SIZE)
            // Reloading from scratch per click is O(n^2); cap the list so
            // unbounded "Load more" clicks cannot grow it without limit.
            .min(500);
        self.state.clear_toast();
        self.load_history(cx, true);
    }

    fn history_clicked(&mut self, oid: String, cx: &mut Context<Self>) {
        if let Some(index) = self.state.find_history_tab(&oid) {
            self.state.active_history_tab = Some(index);
            self.detail_scroll = ScrollHandle::new();
            cx.notify();
            return;
        }
        if let Some(cached) = self.state.history_cache.get(&oid) {
            let view = HistoricCommitView {
                details: cached.details.clone(),
                open_file: cached.open_file.clone(),
                file_diffs: cached.file_diffs.clone(),
                loading_diff_path: None,
                expanded_gaps: cached.expanded_gaps.clone(),
            };
            self.state.history_tabs.push(view);
            self.state.active_history_tab = Some(self.state.history_tabs.len().saturating_sub(1));
            self.detail_scroll = ScrollHandle::new();
            cx.notify();
            return;
        }
        if self.state.busy {
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo_path = self.state.repo_path.clone();
        let msg_oid = oid.clone();
        let (generation, seq) = self.claim_details_load(&oid);
        let background = cx.background_spawn(async move {
            match crate::git::load_commit_details(&repo_path, &oid) {
                Ok(details) => Ok(details),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
                view.apply_commit_details(&msg_oid, generation, seq, result, cx);
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying commit details: {err:#}"),
            }
        })
        .detach();
    }

    fn apply_commit_details(
        &mut self,
        oid: &str,
        generation: u64,
        seq: u64,
        result: Result<CommitDetails, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.details_load_current(oid, generation, seq) {
            log::debug!("dropping stale commit-details load for {oid}");
            return;
        }
        self.detail_scroll = ScrollHandle::new();
        self.state.clear_busy();
        match result {
            Ok(details) => {
                if self.state.history_cache.len() >= crate::git::MAX_HISTORY_CACHE {
                    self.state.history_cache.clear();
                }
                self.state
                    .history_cache
                    .insert(oid.to_string(), HistoricCommitView::new(details.clone()));
                if let Some(index) = self.state.find_history_tab(oid) {
                    self.state.active_history_tab = Some(index);
                } else {
                    self.state
                        .history_tabs
                        .push(HistoricCommitView::new(details));
                    self.state.active_history_tab =
                        Some(self.state.history_tabs.len().saturating_sub(1));
                }
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn history_file_clicked(
        &mut self,
        path: PathBuf,
        old_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let oid = match self.state.active_history() {
            Some(selected) => selected.oid().to_string(),
            None => return,
        };
        let cached = self
            .state
            .active_history()
            .and_then(|selected| selected.file_diffs.get(&path))
            .is_some();
        let switched_file = self
            .state
            .active_history()
            .is_some_and(|selected| selected.open_file.as_deref() != Some(path.as_path()));
        if switched_file {
            self.detail_scroll = ScrollHandle::new();
        }
        if let Some(selected) = self.state.active_history_mut() {
            selected.open_file = Some(path.clone());
            selected.loading_diff_path = if cached { None } else { Some(path.clone()) };
        }
        if !cached {
            let repo_path = self.state.repo_path.clone();
            let msg_oid = oid.clone();
            let msg_path = path.clone();
            let (generation, seq) = self.claim_history_diff_load(&oid, &path);
            let background = cx.background_spawn(async move {
                match crate::git::load_commit_file_diff(
                    &repo_path,
                    &oid,
                    old_path.as_deref(),
                    &path,
                ) {
                    Ok(lines) => Ok(lines),
                    Err(err) => Err(format!("{err:#}")),
                }
            });
            cx.spawn(async move |view, cx| {
                let result = background.await;
                match view.update(cx, |view, cx| {
                    view.apply_history_diff(&msg_oid, &msg_path, generation, seq, result, cx);
                }) {
                    Ok(()) => {}
                    Err(err) => log::error!("view gone while applying historic diff: {err:#}"),
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn apply_history_diff(
        &mut self,
        oid: &str,
        path: &Path,
        generation: u64,
        seq: u64,
        result: Result<Vec<DiffLine>, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.history_diff_load_current(oid, path, generation, seq) {
            log::debug!("dropping stale historic diff load for {}", path.display());
            return;
        }
        let tab_index = match self.state.find_history_tab(oid) {
            Some(index) => index,
            None => return,
        };
        match result {
            Ok(lines) => {
                if let Some(tab) = self.state.history_tabs.get_mut(tab_index) {
                    tab.file_diffs.insert(path.to_path_buf(), lines);
                    if tab.loading_diff_path.as_deref() == Some(path) {
                        tab.loading_diff_path = None;
                    }
                    tab.expanded_gaps.remove(path);
                }
                if let Some(cached) = self.state.history_cache.get_mut(oid)
                    && let Some(tab) = self.state.history_tabs.get(tab_index)
                {
                    cached.file_diffs = tab.file_diffs.clone();
                    cached.open_file = tab.open_file.clone();
                    cached.expanded_gaps = tab.expanded_gaps.clone();
                }
            }
            Err(message) => {
                if let Some(tab) = self.state.history_tabs.get_mut(tab_index)
                    && tab.loading_diff_path.as_deref() == Some(path)
                {
                    tab.loading_diff_path = None;
                }
                self.show_error(format!("diff failed: {message}"), cx);
                return;
            }
        }
        cx.notify();
    }

    fn toggle_history_gap(&mut self, path: PathBuf, gap_index: usize, cx: &mut Context<Self>) {
        let oid = match self.state.active_history() {
            Some(selected) => selected.oid().to_string(),
            None => return,
        };
        if let Some(selected) = self.state.active_history_mut() {
            let entry = selected.expanded_gaps.entry(path.clone()).or_default();
            if !entry.remove(&gap_index) {
                entry.insert(gap_index);
            }
        }
        if let Some(selected) = self.state.active_history() {
            let gaps = selected.expanded_gaps.clone();
            if let Some(cached) = self.state.history_cache.get_mut(&oid) {
                cached.expanded_gaps = gaps;
            }
        }
        cx.notify();
    }

    fn select_history_tab(&mut self, oid: &str, cx: &mut Context<Self>) {
        if let Some(index) = self.state.find_history_tab(oid) {
            if self.state.active_history_tab != Some(index) {
                self.detail_scroll = ScrollHandle::new();
            }
            self.state.active_history_tab = Some(index);
            cx.notify();
        }
    }

    fn close_history_tab(&mut self, oid: &str, cx: &mut Context<Self>) {
        if let Some(index) = self.state.find_history_tab(oid) {
            self.state.close_history_tab(index);
            cx.notify();
        }
    }

    fn back_to_working_copy(&mut self, cx: &mut Context<Self>) {
        self.state.show_working_copy();
        cx.notify();
    }

    // -- Statistics ------------------------------------------------------------

    /// Hover enter/leave on the Changes `i` button. Entering starts the
    /// delayed open (same `TOOLTIP_DELAY` as the native tooltips);
    /// leaving closes at once unless the card is pinned or the cursor
    /// moved onto the card.
    fn stats_button_hover_changed(
        &mut self,
        hovered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            let seq = self
                .state
                .hover_changes_stats_button(window.mouse_position());
            cx.spawn(async move |view, cx| {
                cx.background_executor().timer(TOOLTIP_DELAY).await;
                match view.update(cx, |view, cx| {
                    if seq == view.state.changes_stats_hover_seq
                        && view.state.changes_stats_button_hovered
                        && !view.state.changes_stats_visible
                        && let Some(anchor) = view.state.changes_stats_anchor
                    {
                        view.state.show_changes_stats(anchor);
                        if !view.state.changes_stats_loading {
                            view.load_stats(cx);
                        }
                        cx.notify();
                    }
                }) {
                    Ok(()) => {}
                    Err(err) => log::error!("view gone while opening statistics card: {err:#}"),
                }
            })
            .detach();
        } else {
            self.state.unhover_changes_stats_button();
            self.close_changes_stats_if_unhovered(cx);
        }
    }

    /// Track the cursor over the `i` button so the card anchors where
    /// the hover delay elapsed (ignored once the card is visible).
    fn stats_button_mouse_moved(&mut self, ev: &MouseMoveEvent) {
        self.state.move_changes_stats_anchor(ev.position);
    }

    /// Hover enter/leave on the statistics card itself: entering keeps
    /// a hover-opened card alive while it is being read.
    fn stats_card_hover_changed(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            self.state.hover_changes_stats_card();
        } else {
            self.state.unhover_changes_stats_card();
            self.close_changes_stats_if_unhovered(cx);
        }
    }

    /// Close a hover-opened statistics card immediately once neither
    /// the button nor the card is hovered. Pinned cards stay open.
    fn close_changes_stats_if_unhovered(&mut self, cx: &mut Context<Self>) {
        if self.state.changes_stats_visible
            && !self.state.changes_stats_pinned
            && !self.state.changes_stats_hovered()
        {
            self.state.expire_changes_stats();
            cx.notify();
        }
    }

    /// Click on the `i` button: pin the card open immediately (it then
    /// survives the hover ending) or, when already pinned, close it
    /// outright even though the button is hovered.
    fn stats_button_clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.changes_stats_pinned {
            self.state.unpin_changes_stats();
        } else {
            let was_visible = self.state.changes_stats_visible;
            self.state.pin_changes_stats(window.mouse_position());
            if !was_visible && !self.state.changes_stats_loading {
                self.load_stats(cx);
            }
        }
        cx.notify();
    }

    fn load_stats(&mut self, cx: &mut Context<Self>) {
        // Stale-while-revalidate: keep showing the cached summary while a
        // fresh computation runs, so the card never flickers.
        if self.state.changes_stats_loading {
            return;
        }
        self.state.changes_stats_loading = true;
        let repo_path = self.state.repo_path.clone();
        let generation = self.repo_gen;
        let seq = self.next_seq();
        self.stats_load_seq = seq;
        let background = cx.background_spawn(async move {
            match crate::git::compute_changes_stats(&repo_path) {
                Ok(stats) => Ok(stats),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
                if generation != view.repo_gen || seq != view.stats_load_seq {
                    return;
                }
                view.state.changes_stats_loading = false;
                match result {
                    Ok(stats) => {
                        view.state.changes_stats = Some(stats);
                        view.state.changes_stats_error = None;
                    }
                    Err(message) => {
                        view.state.changes_stats_error = Some(message);
                    }
                }
                cx.notify();
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying statistics: {err:#}"),
            }
        })
        .detach();
    }

    // -- Folder picker ---------------------------------------------------------

    fn pick_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Switching repositories while a git operation is running would
        // let the operation's result land in the new repository's state.
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before switching repositories."
                    .to_string(),
                cx,
            );
            return;
        }
        // Prompt before the picker opens: once a folder is picked the
        // switch is immediate, so unsaved work must be confirmed here.
        // Cancelling the picker afterwards stays a harmless no-op.
        if self.state.has_unsaved_work() {
            self.prompt_confirm(
                window,
                PromptLevel::Warning,
                "Open another repository?",
                Some(
                    "Unsaved inline edits and the current commit draft will be discarded if you \
                     open another repository. Staged changes inside a repository will not be changed.",
                ),
                &["Cancel", "Continue"],
                cx,
                move |view, answer, cx| {
                    if answer == 1 {
                        view.open_repository_picker(cx);
                    }
                },
            );
            return;
        }
        self.open_repository_picker(cx);
    }

    /// Open the native folder picker and, on a successful pick, add
    /// the discovered repository to the sidebar list and activate it.
    fn open_repository_picker(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before switching repositories."
                    .to_string(),
                cx,
            );
            return;
        }
        let generation = self.repo_gen;
        // Native GPUI directory prompt (xdg-desktop-portal via ashpd on
        // Linux, the same backend the previous rfd dependency used).
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open git repository".into()),
        });
        cx.spawn(async move |view, cx| {
            let picked = match receiver.await {
                Ok(result) => result,
                Err(_) => {
                    log::error!("repository picker channel closed unexpectedly");
                    return;
                }
            };
            match view.update(cx, |view, cx| {
                if generation != view.repo_gen {
                    return;
                }
                match picked {
                    Ok(Some(paths)) => {
                        let Some(picked) = paths.into_iter().next() else {
                            log::info!("folder picker cancelled by user");
                            return;
                        };
                        match crate::git::discover_repo(&picked) {
                            Ok(workdir) => view.activate_added_repository(workdir, cx),
                            Err(err) => {
                                let message = format!("{err:#}");
                                log::error!("opening repository failed: {message}");
                                view.show_error(format!("Open failed: {message}"), cx);
                            }
                        }
                    }
                    Ok(None) => log::info!("folder picker cancelled by user"),
                    Err(err) => {
                        log::error!("opening repository failed: {err:#}");
                        view.show_error(format!("Open failed: {err:#}"), cx);
                    }
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone after folder pick: {err:#}"),
            }
        })
        .detach();
    }

    // -- Commit --------------------------------------------------------------
    //
    // Master `CommitPressed`/`CommitFinished`, re-expressed: the title
    // and body live in editor entities, mirrored into the model on
    // render, so here they are read back from state (kept in sync).

    /// Replace the commit title/body editors and their model strings.
    fn set_commit_inputs(&mut self, title: &str, body: &str, cx: &mut Context<Self>) {
        self.title_input
            .update(cx, |input, cx| input.set_text(title, cx));
        self.body_input
            .update(cx, |input, cx| input.set_text(body, cx));
        self.state.commit_title = title.to_string();
        self.state.commit_body = body.to_string();
    }

    fn commit_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        if !self.state.can_commit() {
            let message = if self.state.has_conflicts() {
                "Resolve the conflicted files before committing.".to_string()
            } else if self.state.amending {
                "Finish or cancel the amend first.".to_string()
            } else {
                "Add a commit title and stage at least one file.".to_string()
            };
            self.show_error(message, cx);
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let mut options = crate::git::CommitOptions::new(
            &self.state.commit_title.clone(),
            &self.state.commit_body.clone(),
        );
        options.amend = self.state.amending;
        options.sign_off = self.state.sign_off;
        options.sign = self.state.effective_sign();
        self.spawn_bg(
            cx,
            move || {
                crate::git::create_commit_with_options(&repo, &options)
                    .map_err(|e| format!("{e:#}"))
            },
            |view, result, cx| view.apply_commit_finished(result, cx),
        );
    }

    fn apply_commit_finished(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
        self.state.clear_busy();
        match result {
            Ok(id) => {
                let short: String = id.chars().take(8).collect();
                let was_amending = self.state.amending;
                let detached = self
                    .state
                    .repo_info
                    .as_ref()
                    .is_some_and(|info| info.is_detached());
                log::info!("commit created: {id}");
                self.set_commit_inputs("", "", cx);
                self.state.amending = false;
                self.state.diff_cache.clear();
                self.state.tabs.clear();
                self.state.active_tab = None;
                self.state.show_working_copy();
                self.state.commit_options_open = false;
                if was_amending {
                    self.show_success(format!("Amended commit {short}"), cx);
                } else if detached {
                    self.show_success(
                        format!(
                            "Committed {short} on detached HEAD; create a branch to keep it reachable."
                        ),
                        cx,
                    );
                } else {
                    self.show_success(format!("Committed {short}"), cx);
                }
                self.refresh_status(cx, false);
                self.load_history(cx, false);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    /// Start amending HEAD: prefill title/body from HEAD's message.
    fn amend_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.commit_options_open = false;
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        self.spawn_bg(
            cx,
            move || crate::git::head_message(&repo).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_amend_loaded(result, cx),
        );
    }

    fn apply_amend_loaded(
        &mut self,
        result: Result<(String, String), String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok((title, body)) => {
                self.set_commit_inputs(&title, &body, cx);
                self.state.amending = true;
                self.pending_focus = Some(self.title_input.clone());
                self.show_success(
                    "Amending the last commit; press Amend to replace it.".to_string(),
                    cx,
                );
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    /// Leave amend mode, restoring an empty commit panel.
    fn cancel_amend_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.amending = false;
        self.state.commit_options_open = false;
        self.set_commit_inputs("", "", cx);
        cx.notify();
    }

    /// Soft-undo HEAD (confirm first): changes stay staged.
    fn soft_undo_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.state.busy {
            return;
        }
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            "Undo the last commit (soft)?",
            Some(
                "HEAD moves to its parent; the undone commit's changes stay staged so you can recommit them. The undone message is restored into the editor.",
            ),
            &["Cancel", "Undo last commit"],
            cx,
            |view, answer, cx| {
                if answer == 0 || view.state.busy {
                    return;
                }
                view.state.clear_toast();
                view.begin_busy(cx);
                let repo = view.state.repo_path.clone();
                view.spawn_bg(
                    cx,
                    move || {
                        crate::git::soft_undo_last_commit(&repo)
                            .map_err(|e| format!("{e:#}"))
                    },
                    |view, result, cx| view.apply_soft_undo_finished(result, cx),
                );
            },
        );
    }

    fn apply_soft_undo_finished(
        &mut self,
        result: Result<crate::git::SoftUndoInfo, String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(info) => {
                let short: String = info.oid.chars().take(8).collect();
                self.state.amending = false;
                self.state.commit_options_open = false;
                self.set_commit_inputs(&info.title, &info.body, cx);
                self.show_success(
                    format!("Undid {short}; its changes are staged.").to_string(),
                    cx,
                );
                self.refresh_status(cx, false);
                self.load_history(cx, false);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    /// Abort the in-progress merge (confirm first).
    fn abort_merge_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.prompt_confirm(
            window,
            PromptLevel::Critical,
            "Abort this merge?",
            Some(
                "Index and working copy return to HEAD; merged-in changes and conflict resolutions are discarded.",
            ),
            &["Cancel", "Abort merge"],
            cx,
            |view, answer, cx| {
                if answer == 0 || view.state.busy {
                    return;
                }
                view.state.clear_toast();
                view.begin_busy(cx);
                let repo = view.state.repo_path.clone();
                view.spawn_bg(
                    cx,
                    move || crate::git::abort_merge(&repo).map_err(|e| format!("{e:#}")),
                    |view, result, cx| view.apply_abort_merge_finished(result, cx),
                );
            },
        );
    }

    fn apply_abort_merge_finished(&mut self, result: Result<(), String>, cx: &mut Context<Self>) {
        self.state.clear_busy();
        match result {
            Ok(()) => {
                self.state.diff_cache.clear();
                self.show_success("Merge aborted.".to_string(), cx);
                self.refresh_status(cx, false);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    /// Prepare completing the merge: prefill the prepared merge message.
    fn complete_merge_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        let prepared = self
            .state
            .repo_info
            .as_ref()
            .and_then(|info| info.merge_message.clone());
        let (title, body) = match prepared {
            Some(message) => crate::git::split_message(&message),
            None => {
                let oid = self
                    .state
                    .repo_info
                    .as_ref()
                    .and_then(|info| info.merge_head.clone())
                    .unwrap_or_default();
                let short: String = oid.chars().take(8).collect();
                (format!("Merge commit '{short}'"), String::new())
            }
        };
        self.set_commit_inputs(&title, &body, cx);
        self.pending_focus = Some(self.title_input.clone());
        cx.notify();
    }

    /// Create and attach a branch at the detached HEAD.
    fn create_detached_branch_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let Some(info) = self.state.repo_info.clone() else {
            return;
        };
        let crate::git::HeadKind::Detached(oid) = &info.head else {
            return;
        };
        let short: String = oid.chars().take(7).collect();
        let name = format!("fgcommit-{short}");
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        self.spawn_bg(
            cx,
            move || crate::git::create_branch_at_head(&repo, &name).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_detached_branch_finished(result, cx),
        );
    }

    fn apply_detached_branch_finished(
        &mut self,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(message) => {
                self.show_success(message, cx);
                self.refresh_status(cx, false);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn toggle_sign_off_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.sign_off = !self.state.sign_off;
        cx.notify();
    }

    fn toggle_sign_pressed(&mut self, cx: &mut Context<Self>) {
        let current = self.state.effective_sign().unwrap_or(false);
        self.state.sign_commit = Some(!current);
        cx.notify();
    }

    // -- Diff modes, line selection, partial staging, conflicts -------------

    /// Switch one tab's diff mode (Combined/Staged/Unstaged) and reload.
    fn set_diff_mode(&mut self, path: &Path, mode: crate::git::DiffMode, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.diff_mode = mode;
        let old_path = self
            .state
            .files
            .iter()
            .find(|file| file.path == path)
            .and_then(|file| file.old_path())
            .map(|p| p.to_path_buf());
        if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
            && let Some(tab) = self.state.tabs.get_mut(tab_index)
        {
            tab.diff_mode = mode;
            tab.selected_lines = crate::git::LineSelection::default();
            tab.clear_edits();
        }
        self.state.diff_cache.remove(&path.to_path_buf());
        self.load_diff(path.to_path_buf(), old_path, cx);
        cx.notify();
    }

    /// Toggle one added line in a tab's partial-staging selection.
    fn toggle_added_line(&mut self, path: &Path, new_no: u32, cx: &mut Context<Self>) {
        if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
            && let Some(tab) = self.state.tabs.get_mut(tab_index)
        {
            tab.toggle_added_line(new_no);
        }
        cx.notify();
    }

    /// Toggle one removed line in a tab's partial-staging selection.
    fn toggle_removed_line(&mut self, path: &Path, old_no: u32, cx: &mut Context<Self>) {
        if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
            && let Some(tab) = self.state.tabs.get_mut(tab_index)
        {
            tab.toggle_removed_line(old_no);
        }
        cx.notify();
    }

    /// Stage exactly the selected lines of one tab's file.
    fn stage_selected_pressed(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let Some(tab_index) = self.state.find_tab(&path.to_path_buf()) else {
            return;
        };
        let selection = self.state.tabs[tab_index].selected_lines.clone();
        if selection.is_empty() {
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_path = path.to_path_buf();
        let job_path = msg_path.clone();
        self.spawn_bg(
            cx,
            move || {
                crate::git::stage_selected_lines(&repo, &job_path, &selection)
                    .map_err(|e| format!("{e:#}"))
            },
            move |view, result, cx| view.apply_partial_stage_finished(&msg_path, result, cx),
        );
    }

    fn apply_partial_stage_finished(
        &mut self,
        path: &Path,
        result: Result<usize, String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(count) => {
                if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
                    && let Some(tab) = self.state.tabs.get_mut(tab_index)
                {
                    tab.selected_lines = crate::git::LineSelection::default();
                }
                self.state.diff_cache.remove(&path.to_path_buf());
                self.show_success(format!("Staged {count} selected line(s)."), cx);
                let old_path = self
                    .state
                    .files
                    .iter()
                    .find(|file| file.path == path)
                    .and_then(|file| file.old_path())
                    .map(|p| p.to_path_buf());
                self.refresh_status(cx, false);
                self.load_diff(path.to_path_buf(), old_path, cx);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    /// Resolve a conflicted file by keeping ours or theirs.
    fn resolve_conflict_pressed(
        &mut self,
        path: &Path,
        side: crate::git::ConflictSide,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_path = path.to_path_buf();
        let job_path = msg_path.clone();
        self.spawn_bg(
            cx,
            move || {
                crate::git::resolve_conflict(&repo, &job_path, side).map_err(|e| format!("{e:#}"))
            },
            move |view, result, cx| view.apply_resolve_conflict_finished(&msg_path, result, cx),
        );
    }

    fn apply_resolve_conflict_finished(
        &mut self,
        path: &Path,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(()) => {
                self.state.diff_cache.remove(&path.to_path_buf());
                if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
                    && let Some(tab) = self.state.tabs.get_mut(tab_index)
                {
                    tab.clear_edits();
                }
                self.show_success(format!("Resolved {}.", path.display()), cx);
                let old_path = self
                    .state
                    .files
                    .iter()
                    .find(|file| file.path == path)
                    .and_then(|file| file.old_path())
                    .map(|p| p.to_path_buf());
                self.refresh_status(cx, false);
                if self.state.find_tab(&path.to_path_buf()).is_some() {
                    self.load_diff(path.to_path_buf(), old_path.clone(), cx);
                    self.load_content(path.to_path_buf(), cx);
                }
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    // -- Stage / unstage / discard --------------------------------------------

    fn stage_file_at(&mut self, file: &FileStatus, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        let file = file.clone();
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_file = file.clone();
        self.spawn_bg(
            cx,
            move || crate::git::stage_status(&repo, &file).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_file_stage_finished(msg_file, result, cx),
        );
    }

    fn unstage_file_at(&mut self, file: &FileStatus, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        let file = file.clone();
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_file = file.clone();
        self.spawn_bg(
            cx,
            move || crate::git::unstage_status(&repo, &file).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_file_stage_finished(msg_file, result, cx),
        );
    }

    fn apply_file_stage_finished(
        &mut self,
        file: FileStatus,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(()) => {
                let path = file.path.clone();
                self.state.diff_cache.remove(&path);
                self.refresh_status(cx, false);
                if self.state.find_tab(&path).is_some() {
                    self.load_diff(path, file.old_path().map(|p| p.to_path_buf()), cx);
                }
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn stage_all_pressed(&mut self, unstage: bool, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let files = self.state.files.clone();
        self.spawn_bg(
            cx,
            move || {
                let result = if unstage {
                    crate::git::stage::unstage_all(&repo, &files)
                } else {
                    crate::git::stage::stage_all(&repo, &files)
                };
                result
                    .map(|n| {
                        format!(
                            "{} {n} file(s).",
                            if unstage { "Unstaged" } else { "Staged" }
                        )
                    })
                    .map_err(|e| format!("{e:#}"))
            },
            |view, result, cx| view.apply_bulk_stage_finished(result, cx),
        );
    }

    fn apply_bulk_stage_finished(
        &mut self,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(info) => {
                self.state.diff_cache.clear();
                self.show_success(info, cx);
                self.refresh_status(cx, false);
                let tabs: Vec<(PathBuf, Option<PathBuf>)> = self
                    .state
                    .tabs
                    .iter()
                    .map(|tab| {
                        let old_path = self
                            .state
                            .files
                            .iter()
                            .find(|file| file.path == tab.path)
                            .and_then(|file| file.old_path())
                            .map(|p| p.to_path_buf());
                        (tab.path.clone(), old_path)
                    })
                    .collect();
                for (path, old_path) in tabs {
                    self.load_diff(path, old_path, cx);
                }
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn discard_file_at(&mut self, file: &FileStatus, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        let file = file.clone();
        let path = file.path.clone();
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            &format!("Discard changes to {}?", path.display()),
            Some("This permanently discards staged and unstaged changes to this file."),
            &["Cancel", "Discard changes"],
            cx,
            move |view, answer, cx| {
                if answer == 0 || view.state.busy {
                    return;
                }
                view.state.clear_toast();
                view.begin_busy(cx);
                let repo = view.state.repo_path.clone();
                let msg_file = file.clone();
                view.spawn_bg(
                    cx,
                    move || crate::git::discard_status(&repo, &file).map_err(|e| format!("{e:#}")),
                    move |view, result, cx| view.apply_discard_file_finished(msg_file, result, cx),
                );
            },
        );
    }

    fn apply_discard_file_finished(
        &mut self,
        file: FileStatus,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        let path = file.path.clone();
        match result {
            Ok(()) => {
                self.state.diff_cache.remove(&path);
                if let Some(tab_index) = self.state.find_tab(&path)
                    && let Some(tab) = self.state.tabs.get_mut(tab_index)
                {
                    // The workdir content changed on disk; drop staged
                    // edits so the reload rebuilds a clean model.
                    tab.clear_edits();
                }
                log::warn!(
                    "discarded {} in {}",
                    path.display(),
                    self.state.repo_path.display()
                );
                self.show_success(format!("Discarded {}.", path.display()), cx);
                self.refresh_status(cx, false);
                if self.state.find_tab(&path).is_some() {
                    self.load_diff(path, file.old_path().map(|p| p.to_path_buf()), cx);
                }
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn discard_all_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The menu item owns this click: the root click-outside handler
        // must not close the menu before the prompt opens.
        cx.stop_propagation();
        if self.state.busy {
            return;
        }
        self.prompt_confirm(
            window,
            PromptLevel::Critical,
            "Discard all changes?",
            Some(
                "This permanently discards every staged and unstaged change, including untracked files.",
            ),
            &["Cancel", "Discard all"],
            cx,
            |view, answer, cx| {
                if answer == 0 || view.state.busy {
                    return;
                }
                view.state.clear_toast();
                view.begin_busy(cx);
                let repo = view.state.repo_path.clone();
                view.spawn_bg(
                    cx,
                    move || crate::git::discard_all_changes(&repo).map_err(|e| format!("{e:#}")),
                    |view, result, cx| view.apply_discard_all_finished(result, cx),
                );
            },
        );
    }

    fn apply_discard_all_finished(&mut self, result: Result<(), String>, cx: &mut Context<Self>) {
        self.state.clear_busy();
        match result {
            Ok(()) => {
                log::warn!(
                    "all changes discarded in {}",
                    self.state.repo_path.display()
                );
                self.state.diff_cache.clear();
                self.state.commit_options_open = false;
                self.show_success("All changes discarded.".to_string(), cx);
                self.refresh_status(cx, false);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    // -- Stash ------------------------------------------------------------------

    fn stash_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.commit_options_open = false;
        self.state.stash_editor_open = false;
        self.state.clear_toast();
        self.begin_busy(cx);
        let include_untracked = self.state.stash_include_untracked;
        self.spawn_stash_push(cx, None, include_untracked);
    }

    fn stash_confirmed_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.commit_options_open = false;
        self.state.clear_toast();
        let message = if self.state.stash_message.trim().is_empty() {
            None
        } else {
            Some(self.state.stash_message.clone())
        };
        self.begin_busy(cx);
        let include_untracked = self.state.stash_include_untracked;
        self.spawn_stash_push(cx, message, include_untracked);
    }

    fn spawn_stash_push(
        &mut self,
        cx: &mut Context<Self>,
        message: Option<String>,
        include_untracked: bool,
    ) {
        let repo = self.state.repo_path.clone();
        self.spawn_bg(
            cx,
            move || {
                crate::git::stash_push(&repo, message.as_deref(), include_untracked)
                    .map_err(|e| format!("{e:#}"))
            },
            |view, result, cx| view.apply_stash_finished(result, cx),
        );
    }

    fn apply_stash_finished(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
        self.state.clear_busy();
        match result {
            Ok(info) => {
                log::info!("stash: {info}");
                self.state.diff_cache.clear();
                self.state.commit_options_open = false;
                self.state.stash_editor_open = false;
                self.clear_stash_message_input(cx);
                self.show_success(info, cx);
                self.refresh_status(cx, false);
                if self.state.stash_list_open {
                    self.state.stash_list_loading = true;
                    self.load_stash_list(cx);
                }
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn pop_stash_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.commit_options_open = false;
        self.state.stash_list_open = false;
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_stash_entry(cx, 0, false);
    }

    fn pop_stash_requested(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_stash_entry(cx, index, false);
    }

    fn drop_stash_requested(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            &format!("Delete stash #{index}?"),
            Some("This permanently deletes the stash without applying it."),
            &["Cancel", "Delete stash"],
            cx,
            move |view, answer, cx| {
                if answer == 0 || view.state.busy {
                    return;
                }
                view.state.clear_toast();
                view.begin_busy(cx);
                view.spawn_stash_entry(cx, index, true);
            },
        );
    }

    fn spawn_stash_entry(&mut self, cx: &mut Context<Self>, index: usize, drop: bool) {
        let repo = self.state.repo_path.clone();
        self.spawn_bg(
            cx,
            move || {
                let result = if drop {
                    crate::git::drop_stash(&repo, index)
                } else {
                    crate::git::pop_stash(&repo, index)
                };
                result.map_err(|e| format!("{e:#}"))
            },
            |view, result, cx| view.apply_stash_action_finished(result, cx),
        );
    }

    fn apply_stash_action_finished(
        &mut self,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(info) => {
                log::info!("stash action: {info}");
                self.state.diff_cache.clear();
                self.state.commit_options_open = false;
                self.show_success(info, cx);
                self.refresh_status(cx, false);
                if self.state.stash_list_open {
                    self.state.stash_list_loading = true;
                    self.load_stash_list(cx);
                } else {
                    self.state.stash_list_open = false;
                }
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn load_stash_list(&mut self, cx: &mut Context<Self>) {
        let repo = self.state.repo_path.clone();
        let generation = self.repo_gen;
        let seq = self.next_seq();
        self.stash_list_load_seq = seq;
        self.spawn_bg(
            cx,
            move || crate::git::list_stashes(&repo).map_err(|e| format!("{e:#}")),
            move |view, result, cx| {
                if generation != view.repo_gen || seq != view.stash_list_load_seq {
                    return;
                }
                match view.state.apply_stash_list_loaded(result) {
                    Ok(()) => {}
                    Err(message) => view.show_error(message, cx),
                }
                cx.notify();
            },
        );
    }

    fn open_stash_list_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.open_stash_list();
        self.load_stash_list(cx);
        cx.notify();
    }

    fn close_stash_list_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.close_stash_list();
        cx.notify();
    }

    fn open_stash_editor_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.open_stash_editor();
        // Focus the message field so typing goes to the editor, not to
        // whatever field was focused before the overlay opened.
        self.pending_focus = Some(self.stash_message_input.clone());
        cx.notify();
    }

    fn close_stash_editor_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.close_stash_editor();
        cx.notify();
    }

    fn toggle_untracked_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.toggle_stash_include_untracked();
        cx.notify();
    }

    // -- Commit options menu ------------------------------------------------------

    fn commit_options_toggled_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_commit_options();
        cx.stop_propagation();
        cx.notify();
    }

    fn dismiss_toast_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.clear_toast();
        cx.notify();
    }

    /// Click-outside close for the commit-options menu (root handler):
    /// any left click that reaches the root closes it. Menu item clicks
    /// stop propagation and close it through their own semantics.
    fn root_click_pressed(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        if self.state.commit_options_open {
            self.state.close_commit_options();
            changed = true;
        }
        // Remote dropdowns close on any click that reaches the root;
        // their own toggle/item handlers stop propagation.
        if self.state.remote.remote_dropdown_open || self.state.remote.profile_dropdown_open {
            self.state.remote.remote_dropdown_open = false;
            self.state.remote.profile_dropdown_open = false;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn on_quit_pressed(&mut self, _: &QuitApp, _window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            self.show_info(
                "Wait for the current operation to finish before quitting.".to_string(),
                cx,
            );
            return;
        }
        cx.quit();
    }

    fn on_escape_pressed(
        &mut self,
        _: &CloseOverlays,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.close_overlays_escape();
        self.state.close_commit_options();
        self.clear_branch_input(cx);
        cx.notify();
    }

    // -- History actions ------------------------------------------------------------

    fn history_copy_id(&mut self, oid: String, cx: &mut Context<Self>) {
        self.state.close_history_menu();
        let short: String = oid.chars().take(8).collect();
        cx.write_to_clipboard(ClipboardItem::new_string(oid));
        self.show_success(format!("Commit {short} copied."), cx);
    }

    fn checkout_requested(&mut self, oid: String, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.close_history_menu();
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_history_action(cx, HistoryOp::Checkout(oid));
    }

    fn revert_requested(&mut self, oid: String, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.close_history_menu();
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_history_action(cx, HistoryOp::Revert(oid));
    }

    fn reset_requested(&mut self, oid: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let short: String = oid.chars().take(8).collect();
        self.prompt_confirm(
            window,
            PromptLevel::Critical,
            &format!("Reset current branch to {short}?"),
            Some(
                "Hard reset discards commits after this point from the branch and loses uncommitted changes. Discarded commits stay reachable via reflog.",
            ),
            &["Cancel", "Reset"],
            cx,
            move |view, answer, cx| {
                if answer == 0 || view.state.busy {
                    return;
                }
                view.state.close_history_menu();
                view.state.clear_toast();
                view.begin_busy(cx);
                view.spawn_history_action(cx, HistoryOp::Reset(oid.clone()));
            },
        );
    }

    fn branch_requested(&mut self, oid: String, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let name = self.state.new_branch_name.trim().to_string();
        if name.is_empty() {
            self.show_error("Enter a branch name first.".to_string(), cx);
            return;
        }
        self.clear_branch_input(cx);
        self.state.close_history_menu();
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_history_action(cx, HistoryOp::Branch(name, oid));
    }

    fn spawn_history_action(&mut self, cx: &mut Context<Self>, op: HistoryOp) {
        let repo = self.state.repo_path.clone();
        self.spawn_bg(
            cx,
            move || {
                let result = match &op {
                    HistoryOp::Checkout(oid) => crate::git::checkout_commit(&repo, oid),
                    HistoryOp::Reset(oid) => crate::git::reset_hard_to_commit(&repo, oid),
                    HistoryOp::Revert(oid) => crate::git::revert_commit(&repo, oid),
                    HistoryOp::Branch(name, oid) => {
                        crate::git::create_branch_at_commit(&repo, name, oid)
                    }
                };
                result.map_err(|e| format!("{e:#}"))
            },
            |view, result, cx| view.apply_history_action_finished(result, cx),
        );
    }

    fn apply_history_action_finished(
        &mut self,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(info) => {
                log::info!("history action: {info}");
                self.state.history_context_menu = None;
                self.clear_branch_input(cx);
                self.state.diff_cache.clear();
                self.show_success(info, cx);
                self.refresh_status(cx, false);
                self.load_history(cx, false);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    // -- Context menu lifecycle -------------------------------------------------------

    fn open_history_menu_at(&mut self, oid: String, pos: Point<Pixels>, cx: &mut Context<Self>) {
        self.state.last_cursor = Some(pos);
        self.state.open_history_menu(oid, pos);
        self.pending_focus = Some(self.branch_name_input.clone());
        cx.notify();
    }

    fn menu_backdrop_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.close_overlays_escape();
        self.clear_branch_input(cx);
        cx.notify();
    }

    fn menu_hover_entered(&mut self, _cx: &mut Context<Self>) {
        self.state.hover_history_menu();
    }

    fn menu_hover_exited(&mut self, cx: &mut Context<Self>) {
        let seq = self.state.unhover_history_menu();
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(MENU_HOVER_CLOSE_DELAY).await;
            match view.update(cx, |view, cx| {
                if view.state.history_context_menu.is_some()
                    && should_close_menu(seq, view.state.menu_close_seq, view.state.menu_hovered)
                {
                    view.state.expire_history_menu();
                    view.clear_branch_input(cx);
                    cx.notify();
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while expiring context menu: {err:#}"),
            }
        })
        .detach();
    }

    // -- Diff toolbar tab actions -------------------------------------------------------

    fn stage_tab(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let path = path.to_path_buf();
        let tab_index = self.state.find_tab(&path);
        if tab_index
            .and_then(|i| self.state.tabs.get(i))
            .is_some_and(|t| t.is_dirty())
        {
            self.show_info("Save changes before staging.".to_string(), cx);
            return;
        }
        let Some(file) = self
            .state
            .files
            .iter()
            .find(|file| file.path == path)
            .cloned()
        else {
            return;
        };
        self.state.show_working_copy();
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_file = file.clone();
        self.spawn_bg(
            cx,
            move || crate::git::stage_status(&repo, &file).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_file_stage_finished(msg_file, result, cx),
        );
    }

    fn unstage_tab(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let path = path.to_path_buf();
        let Some(file) = self
            .state
            .files
            .iter()
            .find(|file| file.path == path)
            .cloned()
        else {
            return;
        };
        self.state.show_working_copy();
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_file = file.clone();
        self.spawn_bg(
            cx,
            move || crate::git::unstage_status(&repo, &file).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_file_stage_finished(msg_file, result, cx),
        );
    }

    fn discard_tab(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        let path = path.to_path_buf();
        let Some(file) = self
            .state
            .files
            .iter()
            .find(|file| file.path == path)
            .cloned()
        else {
            return;
        };
        self.prompt_confirm(
            window,
            PromptLevel::Warning,
            &format!("Discard changes to {}?", path.display()),
            Some("This permanently discards staged and unstaged changes to this file."),
            &["Cancel", "Discard changes"],
            cx,
            move |view, answer, cx| {
                if answer == 0 || view.state.busy {
                    return;
                }
                view.state.clear_toast();
                view.begin_busy(cx);
                let repo = view.state.repo_path.clone();
                let msg_file = file.clone();
                view.spawn_bg(
                    cx,
                    move || crate::git::discard_status(&repo, &file).map_err(|e| format!("{e:#}")),
                    move |view, result, cx| view.apply_discard_file_finished(msg_file, result, cx),
                );
            },
        );
    }

    // -- Inline row editors ---------------------------------------------------
    //
    // The entity registry below mirrors DiffTab::row_contents: each
    // visible editable row owns a TextFieldView entity (created and
    // subscribed once, then persistent across re-renders). Typing syncs
    // entity -> model via observe; structural transitions (split/
    // merge/paste/revert/save) write the model first, then force-sync
    // muster states back into the entities and move GPUI focus.

    /// Ensure editor entities exist for every row of `path`'s tab and
    /// prune stale ones. With `force`, entity states are overwritten
    /// from the model mirrors (caret included); otherwise existing
    /// entities keep their live caret/selection untouched.
    fn sync_row_editors(&mut self, path: &Path, cx: &mut Context<Self>, force: bool) {
        let keys: Vec<RowKey> = match self.state.find_tab(&path.to_path_buf()) {
            Some(tab_index) => match self.state.tabs.get(tab_index) {
                // Only rows visible in the current inline layout get an
                // editor entity; rows hidden inside collapsed gaps stay
                // model-only until the gap expands (toggle syncs then).
                Some(tab) => {
                    let visible: HashSet<RowKey> = build_inline_items(tab)
                        .iter()
                        .filter_map(|item| match item {
                            InlineItem::File { base_idx } => Some(RowKey::Base(*base_idx)),
                            InlineItem::Extra { anchor, id } => Some(RowKey::Extra {
                                anchor: *anchor,
                                id: *id,
                            }),
                            _ => None,
                        })
                        .collect();
                    tab.row_contents
                        .keys()
                        .copied()
                        .filter(|key| visible.contains(key))
                        .collect()
                }
                None => Vec::new(),
            },
            None => Vec::new(),
        };
        for key_ref in &keys {
            let key = *key_ref;
            let seed = self
                .state
                .find_tab(&path.to_path_buf())
                .and_then(|i| self.state.tabs.get(i))
                .and_then(|tab| tab.row_contents.get(&key).cloned());
            let Some(seed) = seed else { continue };
            let map_key = (path.to_path_buf(), key);
            let entity = match self.row_editors.get(&map_key) {
                Some(existing) => {
                    if force {
                        existing.update(cx, |input, cx| input.replace_state(seed, cx));
                    }
                    existing.clone()
                }
                None => {
                    let created = cx.new(TextFieldView::new_inline_row);
                    created.update(cx, |input, cx| input.replace_state(seed, cx));
                    let event_path = path.to_path_buf();
                    cx.subscribe(&created, move |view, _emitter, event, cx| {
                        view.on_row_editor_event(event_path.clone(), key, event, cx);
                    })
                    .detach();
                    let obs_path = path.to_path_buf();
                    let obs_key = key;
                    cx.observe(&created, move |view, emitter, cx| {
                        let text = emitter.read(cx).state().text().to_string();
                        view.sync_row_from_entity(&obs_path, obs_key, text, emitter, cx);
                    })
                    .detach();
                    self.row_editors.insert(map_key, created.clone());
                    created
                }
            };
            let _ = entity;
        }
        let valid: HashSet<RowKey> = keys.iter().copied().collect();
        self.row_editors
            .retain(|(p, k), _| p != path || valid.contains(k));
    }

    /// Entity edit -> model sync (observe handler). While busy, the
    /// edit is rolled back to the mirror (master froze RowAction
    /// during background tasks so a save snapshot cannot race typing).
    fn sync_row_from_entity(
        &mut self,
        path: &Path,
        key: RowKey,
        text: String,
        emitter: Entity<TextFieldView>,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            let mirror = self
                .state
                .find_tab(&path.to_path_buf())
                .and_then(|i| self.state.tabs.get(i))
                .and_then(|tab| tab.row_contents.get(&key).cloned());
            if let Some(mirror) = mirror {
                emitter.update(cx, |input, cx| input.replace_state(mirror, cx));
            }
            return;
        }
        if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
            && let Some(tab) = self.state.tabs.get_mut(tab_index)
            && tab.row_contents.contains_key(&key)
        {
            tab.set_row_text(key, &text);
            tab.sync_row(key);
        }
        cx.notify();
    }

    fn request_row_focus(&mut self, path: &Path, key: RowKey) {
        if let Some(entity) = self.row_editors.get(&(path.to_path_buf(), key)) {
            self.pending_focus = Some(entity.clone());
        }
    }

    /// Structural row events from a row editor (master RowAction
    /// Enter/Backspace-at-start/Delete-at-end/paste branches, plus
    /// Up/Down focus movement across rows).
    fn on_row_editor_event(
        &mut self,
        path: PathBuf,
        key: RowKey,
        event: &TextFieldEvent,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        let Some(tab_index) = self.state.find_tab(&path) else {
            return;
        };
        let editable = self
            .state
            .tabs
            .get(tab_index)
            .is_some_and(|tab| tab.can_edit_inline() && tab.row_contents.contains_key(&key));
        if !editable {
            return;
        }
        // Snapshot the live caret/column from the emitting entity.
        let live = self
            .row_editors
            .get(&(path.clone(), key))
            .map(|entity| entity.read(cx).state().clone());
        let tab_path = path.clone();
        match event {
            // Row editors never emit Submitted (Enter is EnterPressed).
            TextFieldEvent::Submitted => {}
            TextFieldEvent::EnterPressed => {
                let caret = live.as_ref().map_or(0, |s| s.cursor());
                let result = self
                    .state
                    .tabs
                    .get_mut(tab_index)
                    .and_then(|tab| tab.split_row_at(key, caret).ok());
                match result {
                    Some(new_key) => {
                        self.sync_row_editors(&tab_path, cx, true);
                        self.request_row_focus(&tab_path, new_key);
                    }
                    None => self.rollback_row_break(&tab_path, cx),
                }
            }
            TextFieldEvent::BackspaceAtStart => {
                let next_before = self
                    .state
                    .tabs
                    .get(tab_index)
                    .and_then(|tab| tab.next_key(key));
                let merged = self
                    .state
                    .tabs
                    .get_mut(tab_index)
                    .and_then(|tab| tab.merge_up(key));
                match merged {
                    Some(prev_key) => {
                        self.sync_row_editors(&tab_path, cx, true);
                        self.request_row_focus(&tab_path, prev_key);
                    }
                    None => {
                        let removed = self
                            .state
                            .tabs
                            .get_mut(tab_index)
                            .is_some_and(|tab| tab.remove_first_row_if_empty(key));
                        if removed {
                            self.sync_row_editors(&tab_path, cx, false);
                            if let Some(next) = next_before {
                                self.request_row_focus(&tab_path, next);
                            }
                        }
                    }
                }
            }
            TextFieldEvent::DeleteAtEnd => {
                let merged = self
                    .state
                    .tabs
                    .get_mut(tab_index)
                    .is_some_and(|tab| tab.merge_down(key));
                if merged {
                    self.sync_row_editors(&tab_path, cx, true);
                    self.request_row_focus(&tab_path, key);
                }
            }
            TextFieldEvent::MoveUp | TextFieldEvent::MoveDown => {
                let down = matches!(event, TextFieldEvent::MoveDown);
                let target = self.state.tabs.get(tab_index).and_then(|tab| {
                    if down {
                        tab.next_key(key)
                    } else {
                        tab.prev_key(key)
                    }
                });
                if let Some(target) = target {
                    let column = live.as_ref().map_or(0, |s| s.caret_grapheme_index());
                    if let Some(entity) = self.row_editors.get(&(tab_path.clone(), target)).cloned()
                    {
                        let mirror = self
                            .state
                            .tabs
                            .get(tab_index)
                            .and_then(|tab| tab.row_contents.get(&target).cloned());
                        if let Some(mut mirror) = mirror {
                            let offset = mirror.offset_at_grapheme(column);
                            mirror.move_to(offset);
                            entity.update(cx, |input, cx| input.replace_state(mirror, cx));
                        }
                    }
                    self.request_row_focus(&tab_path, target);
                    if let Some(tab) = self.state.tabs.get(tab_index) {
                        let items = build_inline_items(tab);
                        if let Some(pos) = items.iter().position(|item| match item {
                            InlineItem::File { base_idx } => RowKey::Base(*base_idx) == target,
                            InlineItem::Extra { anchor, id } => {
                                RowKey::Extra {
                                    anchor: *anchor,
                                    id: *id,
                                } == target
                            }
                            _ => false,
                        }) {
                            self.working_scroll.scroll_to_item(pos);
                        }
                    }
                }
            }
            TextFieldEvent::Paste(text) => {
                let selection = live.as_ref().map_or(0..0, |s| s.selection_range());
                let result = self
                    .state
                    .tabs
                    .get_mut(tab_index)
                    .and_then(|tab| tab.paste_into_row(key, selection, text).ok());
                match result {
                    Some(focus_key) => {
                        self.sync_row_editors(&tab_path, cx, true);
                        // Caret lands at the end of the inserted text in
                        // its row (master paste caret, approximated).
                        if let Some(entity) = self
                            .row_editors
                            .get(&(tab_path.clone(), focus_key))
                            .cloned()
                        {
                            entity.update(cx, |input, cx| {
                                let end = input.state().text().len();
                                let mut state = input.state().clone();
                                state.move_to(end);
                                input.replace_state(state, cx);
                            });
                        }
                        self.request_row_focus(&tab_path, focus_key);
                    }
                    None => self.rollback_row_break(&tab_path, cx),
                }
            }
        }
        cx.notify();
    }

    /// Cap rollback after an over-limit split/paste (master
    /// `build_contents` rollback + error toast).
    fn rollback_row_break(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
            && let Some(tab) = self.state.tabs.get_mut(tab_index)
        {
            tab.build_contents();
        }
        self.sync_row_editors(path, cx, true);
        self.show_error("Too many inserted lines.".to_string(), cx);
    }

    /// Toolbar "+ Add line" at the end of the file (master
    /// `InlineAddLine(tab_index, base_lines.len())`).
    fn add_line_pressed(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let Some(tab_index) = self.state.find_tab(&path.to_path_buf()) else {
            return;
        };
        let (path, new_key) = {
            let Some(tab) = self.state.tabs.get(tab_index) else {
                return;
            };
            if !tab.can_edit_inline() {
                return;
            }
            if tab.inserted_line_count() >= crate::git::diff::MAX_DIFF_LINES {
                self.show_error("Too many inserted lines.".to_string(), cx);
                return;
            }
            (tab.path.clone(), tab.base_lines.len())
        };
        let anchor = new_key;
        let Some(tab) = self.state.tabs.get_mut(tab_index) else {
            return;
        };
        let pos = tab.inserted_before.get(&anchor).map_or(0, Vec::len);
        let id = tab.insert_extra_at(anchor, pos, String::new());
        let new_key = RowKey::Extra { anchor, id };
        self.sync_row_editors(&path, cx, false);
        self.request_row_focus(&path, new_key);
        cx.notify();
    }

    /// Revert unsaved inline edits (master `RevertTabEdits`).
    fn revert_tab_edits(&mut self, path: &Path, cx: &mut Context<Self>) {
        let tab_index = match self.state.find_tab(&path.to_path_buf()) {
            Some(index) => index,
            None => return,
        };
        let path = match self.state.tabs.get_mut(tab_index) {
            Some(tab) => {
                tab.clear_edits();
                tab.path.clone()
            }
            None => return,
        };
        self.sync_row_editors(&path, cx, true);
        self.show_success("Inline edits reverted.".to_string(), cx);
    }

    /// Save the inline-edited tab (master `SaveTab`): renders the full
    /// file through `git::render_inline_save` and writes it via
    /// `git::save_file_content` on the background executor. Gated by
    /// `can_edit_inline()` + dirty so an incomplete model can never
    /// drop lines.
    fn save_tab(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let Some(tab_index) = self.state.find_tab(&path.to_path_buf()) else {
            return;
        };
        // A reload raced these edits: the base on disk no longer matches
        // the editing model, so saving would silently overwrite the
        // external change. Make the user revert or reopen explicitly.
        if self
            .state
            .tabs
            .get(tab_index)
            .is_some_and(|t| t.stale_model)
        {
            self.show_error(
                "This file changed on disk while you were editing. Revert the edits or close and reopen the tab before saving."
                    .to_string(),
                cx,
            );
            return;
        }
        let (path, content) = match self.state.tabs.get(tab_index) {
            Some(tab) if tab.can_edit_inline() && tab.is_dirty() => {
                let inserted: HashMap<usize, Vec<String>> = tab
                    .inserted_before
                    .iter()
                    .map(|(anchor, extras)| {
                        (*anchor, extras.iter().map(|e| e.text.clone()).collect())
                    })
                    .collect();
                (
                    tab.path.clone(),
                    crate::git::render_inline_save(
                        &tab.base_lines,
                        &tab.line_overrides,
                        &tab.deleted_lines,
                        &inserted,
                        tab.final_newline,
                    ),
                )
            }
            _ => return,
        };
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_path = path.clone();
        self.spawn_bg(
            cx,
            move || {
                crate::git::save_file_content(&repo, &path, &content)
                    .map(|()| content)
                    .map_err(|e| format!("{e:#}"))
            },
            |view, result, cx| view.apply_save_finished(msg_path, result, cx),
        );
    }

    fn apply_save_finished(
        &mut self,
        path: PathBuf,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        match result {
            Ok(saved) => {
                let tab_open = self.state.find_tab(&path).is_some();
                let repo_path = self.state.repo_path.clone();
                if let Some(tab_index) = self.state.find_tab(&path)
                    && let Some(tab) = self.state.tabs.get_mut(tab_index)
                {
                    let (lines, final_newline) = crate::git::split_content_lines(&saved);
                    tab.base_lines = lines;
                    tab.final_newline = final_newline;
                    tab.clear_edits();
                    tab.snapshot_disk_state(&repo_path);
                }
                self.state.diff_cache.remove(&path);
                self.sync_row_editors(&path, cx, true);
                if tab_open {
                    self.show_success("File saved.".to_string(), cx);
                }
                let old_path = self
                    .state
                    .files
                    .iter()
                    .find(|file| file.path == path)
                    .and_then(|file| file.old_path())
                    .map(|p| p.to_path_buf());
                self.refresh_status(cx, false);
                self.load_diff(path, old_path, cx);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    fn on_open_clicked(
        &mut self,
        _event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pick_folder(window, cx);
    }

    fn on_toggle_repo_sidebar_clicked(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.toggle_repo_sidebar();
        self.persist_repositories(cx, true);
        cx.notify();
    }

    fn on_toggle_remote_sidebar_clicked(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.toggle_remote_sidebar();
        self.persist_repositories(cx, true);
        if self.state.remote_open() {
            self.refresh_status(cx, false);
        }
        cx.notify();
    }

    fn on_refresh_status_clicked(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_status(cx, true);
    }

    fn on_refresh_history_clicked(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_history(cx);
    }
}

// ---------------------------------------------------------------------------
// Shared little elements
// ---------------------------------------------------------------------------

/// Finish a stateful button element: pointer cursor, hover/pressed theme
/// colors, keyboard focusability (Tab reach + Enter/Space activation via
/// GPUI's click mapping) and a click (mouse-up) handler. Disabled buttons
/// get none of that — no handler, no pointer cursor, not tabbable.
fn finish_button<H>(
    element: gpui::Stateful<gpui::Div>,
    disabled: bool,
    hover_bg: gpui::Rgba,
    pressed_bg: gpui::Rgba,
    handler: H,
) -> gpui::Stateful<gpui::Div>
where
    H: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    if disabled {
        element
    } else {
        element
            .cursor_pointer()
            .hover(|this| this.bg(hover_bg))
            .active(|this| this.bg(pressed_bg))
            .focus(|this| this.border_color(theme::accent()))
            .focusable()
            .tab_stop(true)
            .on_click(handler)
    }
}

/// Idle/hover/pressed backgrounds for a button kind from the theme tokens.
fn button_bg(kind: ButtonKind, hovered: bool, pressed: bool, disabled: bool) -> gpui::Rgba {
    match kind {
        ButtonKind::Soft => theme::soft_button_color(hovered, pressed, disabled),
        ButtonKind::Danger => theme::danger_button_color(hovered, pressed, disabled),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonKind {
    Soft,
    Danger,
}

/// Themed modal prompt rendered by GPUI's prompt machinery (registered
/// via `App::set_prompt_builder` in `run()`). Replaces the hand-rolled
/// two-step "arm then confirm" toast flow for destructive actions:
/// GPUI owns modality, focus trapping/restore and answer delivery.
struct ThemePromptView {
    message: String,
    detail: Option<String>,
    actions: Vec<gpui::SharedString>,
    focus: FocusHandle,
}

impl ThemePromptView {
    fn on_cancel(&mut self, _: &PromptCancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(PromptResponse(0));
        cx.stop_propagation();
    }
}

impl EventEmitter<PromptResponse> for ThemePromptView {}

impl Focusable for ThemePromptView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ThemePromptView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.actions.len();
        let buttons: Vec<AnyElement> = self
            .actions
            .iter()
            .enumerate()
            .map(|(ix, label)| {
                let emphasized = total > 1 && ix + 1 == total;
                let bg = if emphasized {
                    theme::danger_button_color(false, false, false)
                } else {
                    theme::soft_button_color(false, false, false)
                };
                div()
                    .id(("prompt-answer", ix))
                    .px_3()
                    .py_1()
                    .rounded(px(theme::RADIUS_BUTTON))
                    .bg(bg)
                    .border_1()
                    .border_color(theme::border_color())
                    .text_color(if emphasized {
                        theme::danger_button_text(true, false, false)
                    } else {
                        theme::text_primary()
                    })
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .cursor_pointer()
                    .hover(|this| {
                        this.bg(if emphasized {
                            theme::danger_button_color(true, false, false)
                        } else {
                            theme::soft_button_color(true, false, false)
                        })
                    })
                    .on_click(cx.listener(move |_view, _ev, _w, cx| {
                        cx.emit(PromptResponse(ix));
                        cx.stop_propagation();
                    }))
                    .child(label.clone())
                    .into_any_element()
            })
            .collect();
        let card = div()
            .w(px(360.))
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded(px(theme::RADIUS_MENU))
            .bg(theme::context_menu_surface())
            .border_1()
            .border_color(theme::border_color())
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_primary())
                    .child(self.message.clone()),
            )
            .children(self.detail.clone().map(|detail| {
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child(detail)
                    .into_any_element()
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .children(buttons),
            );
        div()
            .key_context("FgPrompt")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::on_cancel))
            .size_full()
            .relative()
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .bg(gpui::rgba(0x000000aa)),
            )
            .child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(card),
            )
    }
}

/// Floating preview rendered while a sidebar avatar is dragged,
/// centered on the cursor like the GPUI drag-and-drop example.
struct RepoDragPreview {
    initials: String,
    background: gpui::Rgba,
    foreground: gpui::Rgba,
    position: Point<Pixels>,
}

impl Render for RepoDragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let half = px(theme::REPO_AVATAR_SIZE / 2.0);
        div()
            .pl(self.position.x - half)
            .pt(self.position.y - half)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(theme::REPO_AVATAR_SIZE))
                    .h(px(theme::REPO_AVATAR_SIZE))
                    .rounded(px(theme::RADIUS_AVATAR))
                    .bg(self.background)
                    .border_1()
                    .border_color(theme::accent())
                    .text_color(self.foreground)
                    .text_size(px(theme::TEXT_SIZE_TITLE))
                    .shadow_md()
                    .child(self.initials.clone()),
            )
    }
}

/// Native GPUI tooltip content: a small dark pill. Rendered by GPUI's
/// tooltip machinery (delay, edge flipping/clipping) instead of the
/// previous hand-tracked absolute layer.
struct TooltipView {
    text: String,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded(px(theme::RADIUS_INPUT))
            .bg(theme::tooltip_background())
            .border_1()
            .border_color(theme::border_color())
            .text_color(theme::text_primary())
            .text_size(px(theme::TEXT_SIZE_BUTTON))
            .child(self.text.clone())
    }
}

/// Attach the native delayed tooltip to a stateful button element.
fn with_button_tooltip(
    element: gpui::Stateful<gpui::Div>,
    text: &str,
) -> gpui::Stateful<gpui::Div> {
    let owned = text.to_string();
    element
        .tooltip(move |_window, cx| {
            cx.new(|_| TooltipView {
                text: owned.clone(),
            })
            .into()
        })
        .tooltip_show_delay(TOOLTIP_DELAY)
}

/// Full-width context-menu entry button (soft, or danger for destructive
/// actions); dimmed while `disabled`.
fn menu_button<H>(
    id: &'static str,
    label: String,
    disabled: bool,
    danger: bool,
    handler: H,
) -> gpui::Stateful<gpui::Div>
where
    H: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    let kind = if danger {
        ButtonKind::Danger
    } else {
        ButtonKind::Soft
    };
    let fg = if danger {
        theme::danger_button_text(false, false, disabled)
    } else if disabled {
        theme::text_muted()
    } else {
        theme::text_primary()
    };
    let border = if danger {
        theme::danger_button_border()
    } else {
        theme::border_color()
    };
    let button = div()
        .id(id)
        .w_full()
        .px_3()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(button_bg(kind, false, false, disabled))
        .text_color(fg)
        .text_size(px(theme::TEXT_SIZE_BODY))
        .border_1()
        .border_color(border)
        .child(label);
    finish_button(
        button,
        disabled,
        button_bg(kind, true, false, disabled),
        button_bg(kind, false, true, disabled),
        handler,
    )
}

/// Width behavior of a commit-panel menu button.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitMenuButtonWidth {
    /// Grow to fill the row (Stash changes / Pop stash labels).
    Flex,
    /// Fixed-width centered redirect glyph ("›").
    Redirect,
    /// Full-width row (Discard all changes).
    Full,
}

/// Secondary button in the commit panel's actions menu: fixed compact
/// height, button-sized label text and a border for both the soft and
/// danger kinds, so every item in the menu lines up at the same size.
fn commit_menu_button<H>(
    id: &'static str,
    label: String,
    danger: bool,
    disabled: bool,
    width: CommitMenuButtonWidth,
    handler: H,
) -> gpui::Stateful<gpui::Div>
where
    H: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    let kind = if danger {
        ButtonKind::Danger
    } else {
        ButtonKind::Soft
    };
    let fg = if danger {
        theme::danger_button_text(false, false, disabled)
    } else if disabled {
        theme::text_muted()
    } else {
        theme::text_primary()
    };
    let border = if danger {
        theme::danger_button_border()
    } else {
        theme::border_color()
    };
    // The redirect glyph uses the title text size so it stays legible,
    // but its box is fixed-size and centered like every other item.
    let text_size = if width == CommitMenuButtonWidth::Redirect {
        theme::TEXT_SIZE_TITLE
    } else {
        theme::TEXT_SIZE_BUTTON
    };
    let button = div()
        .flex()
        .items_center()
        .h(px(theme::BUTTON_HEIGHT_COMPACT))
        .px_2()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(button_bg(kind, false, false, disabled))
        .text_color(fg)
        .text_size(px(text_size))
        .border_1()
        .border_color(border)
        .when(width == CommitMenuButtonWidth::Flex, |this| this.flex_1())
        .when(width == CommitMenuButtonWidth::Full, |this| this.w_full())
        .when(width == CommitMenuButtonWidth::Redirect, |this| {
            this.w(px(theme::BUTTON_WIDTH_REDIRECT)).justify_center()
        })
        .id(id)
        .child(label);
    finish_button(
        button,
        disabled,
        button_bg(kind, true, false, disabled),
        button_bg(kind, false, true, disabled),
        handler,
    )
}

/// Invisible full-screen backdrop that dismisses overlays on click.
/// Callers must wrap the overlay card in `div().occlude()` so clicks
/// inside the card never reach this backdrop's mouse-down handler.
fn overlay_backdrop(
    entity: Entity<AppView>,
    close: impl Fn(&mut AppView, &mut Context<AppView>) + 'static,
) -> AnyElement {
    let close = std::rc::Rc::new(close);
    let left_close = close.clone();
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .on_mouse_down(
            MouseButton::Left,
            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                left_close(view, cx)
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            entity_handler(entity, move |view, _ev, _w, cx| close(view, cx)),
        )
        .into_any_element()
}

/// Accent "Open repo..." header button with a folder icon.
fn open_button() -> gpui::Stateful<gpui::Div> {
    div()
        .id("open-repo")
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .px_3()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(theme::accent())
        .text_color(theme::text_on_light_accent())
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .child(
            svg()
                .path("icons/folder-open.svg")
                .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                .text_color(theme::text_on_light_accent()),
        )
        .child("Open repo...")
}

/// Header toggle for the repositories sidebar, shown right of the
/// Open repo button. Accent-filled while the sidebar is open.
fn repo_sidebar_toggle_button(open: bool) -> gpui::Stateful<gpui::Div> {
    let foreground = if open {
        theme::text_on_light_accent()
    } else {
        theme::text_primary()
    };
    div()
        .id("toggle-repo-sidebar")
        .flex()
        .items_center()
        .justify_center()
        .w(px(theme::BUTTON_HEIGHT_PRIMARY))
        .h(px(theme::BUTTON_HEIGHT_PRIMARY))
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(if open {
            theme::accent()
        } else {
            theme::soft_button_color(false, false, false)
        })
        .border_1()
        .border_color(if open {
            theme::accent()
        } else {
            theme::border_color()
        })
        .text_color(foreground)
        .child(
            svg()
                .path("icons/repo-sidebar.svg")
                .size(px(theme::HEADER_BUTTON_ICON_SIZE))
                .text_color(foreground),
        )
}

/// Refresh icon button (changes/history headers); dimmed while busy.
fn refresh_icon_button(id: &'static str, busy: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(theme::ICON_BUTTON_SIZE))
        .h(px(theme::ICON_BUTTON_SIZE))
        .rounded(px(theme::RADIUS_ICON_BUTTON))
        .bg(theme::soft_button_color(false, false, busy))
        .border_1()
        .border_color(theme::border_color())
        .text_color(if busy {
            theme::text_muted()
        } else {
            theme::text_primary()
        })
        .text_size(px(theme::TEXT_SIZE_TITLE))
        .child("\u{21bb}")
}

/// Soft labeled button (Stage all / Unstage all / Load more); dimmed when
/// `disabled`. Execution lands in Milestone 3; these render state only.
fn soft_labeled_button(
    id: &'static str,
    label: String,
    disabled: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(theme::soft_button_color(false, false, disabled))
        .border_1()
        .border_color(theme::border_color())
        .text_color(if disabled {
            theme::text_muted()
        } else {
            theme::text_primary()
        })
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .child(label)
}

/// Attach click + hover/pressed/focus behavior to a soft labeled button.
fn finish_soft_button<H>(
    element: gpui::Stateful<gpui::Div>,
    disabled: bool,
    handler: H,
) -> gpui::Stateful<gpui::Div>
where
    H: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    finish_button(
        element,
        disabled,
        theme::soft_button_color(true, false, disabled),
        theme::soft_button_color(false, true, disabled),
        handler,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowTone {
    Added,
    Removed,
    Hunk,
    Plain,
}

fn tone_of(kind: DiffLineKind) -> RowTone {
    match kind {
        DiffLineKind::Added => RowTone::Added,
        DiffLineKind::Removed => RowTone::Removed,
        DiffLineKind::HunkHeader | DiffLineKind::Binary => RowTone::Hunk,
        DiffLineKind::Context => RowTone::Plain,
    }
}

fn sign_of(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Added => "+",
        DiffLineKind::Removed => "-",
        DiffLineKind::Context => " ",
        DiffLineKind::HunkHeader | DiffLineKind::Binary => "═",
    }
}

fn gutter_no(number: Option<u32>) -> String {
    number.map_or("    ".to_string(), |n| format!("{n:>4}"))
}

/// Render a single read-only diff line as `old | new | sign | content`.
fn diff_line_element(line: &DiffLine) -> AnyElement {
    let tone = tone_of(line.kind);
    let (sign_color, code_color) = match tone {
        RowTone::Added => (
            theme::status_color(crate::git::FileChangeKind::Added),
            theme::text_primary(),
        ),
        RowTone::Removed => (
            theme::status_color(crate::git::FileChangeKind::Deleted),
            theme::text_primary(),
        ),
        RowTone::Hunk => (
            theme::status_color(crate::git::FileChangeKind::Renamed),
            theme::text_muted(),
        ),
        RowTone::Plain => (theme::text_muted(), theme::text_muted()),
    };
    let background = match tone {
        RowTone::Added => Some(theme::added_background()),
        RowTone::Removed => Some(theme::removed_background()),
        RowTone::Hunk => Some(theme::hunk_background()),
        RowTone::Plain => None,
    };
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .px_2()
        .py(px(2.))
        .rounded(px(theme::RADIUS_DIFF_ROW))
        .child(
            div()
                .w(px(34.))
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .child(gutter_no(line.old_lineno)),
        )
        .child(
            div()
                .w(px(34.))
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .child(gutter_no(line.new_lineno)),
        )
        .child(
            div()
                .w(px(14.))
                .text_center()
                .text_color(sign_color)
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(sign_of(line.kind).to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(code_color)
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(line.content.clone()),
        );
    if let Some(bg) = background {
        row = row.bg(bg);
    }
    row.into_any_element()
}

/// Clickable gap row showing how many unchanged lines are hidden;
/// `make_gap(gap_index)` provides the mouse handler for the whole row.
fn gap_row_element<H>(
    gap_index: usize,
    hidden_count: usize,
    old_start: Option<u32>,
    old_end: Option<u32>,
    new_start: Option<u32>,
    new_end: Option<u32>,
    handler: H,
) -> AnyElement
where
    H: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    let range = match (old_start, old_end, new_start, new_end) {
        (Some(old_a), Some(old_b), Some(new_a), Some(new_b)) => {
            format!(" (old {old_a}-{old_b}, new {new_a}-{new_b})")
        }
        _ => String::new(),
    };
    let label = format!("Show {hidden_count} hidden lines{range}");
    let row = div()
        .id(("diff-gap", gap_index))
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .w_full()
        .px_2()
        .py(px(2.))
        .rounded(px(theme::RADIUS_DIFF_ROW))
        .bg(theme::hunk_gap_color(false, false, false))
        .border_1()
        .border_color(theme::hunk_gap_border())
        .child(
            div()
                .w(px(14.))
                .text_center()
                .text_color(theme::status_color(crate::git::FileChangeKind::Renamed))
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child("═"),
        )
        .child(
            div()
                .text_color(theme::text_primary())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(label),
        );
    finish_button(
        row,
        false,
        theme::hunk_gap_color(true, false, false),
        theme::hunk_gap_color(false, true, false),
        handler,
    )
    .into_any_element()
}

/// Build read-only diff rows for `lines`, delegating gap clicks to
/// `make_gap`, which returns the mouse handler for a gap index.
fn diff_row_elements<G, H>(
    lines: &[DiffLine],
    expanded: &HashSet<usize>,
    make_gap: G,
) -> Vec<AnyElement>
where
    G: Fn(usize) -> H,
    H: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    let mut rows = Vec::new();
    for item in collapse_diff_lines(lines, expanded) {
        match item {
            DiffViewItem::Line(line) => rows.push(diff_line_element(line)),
            DiffViewItem::Gap {
                gap_index,
                hidden_count,
                old_start,
                old_end,
                new_start,
                new_end,
            } => {
                rows.push(gap_row_element(
                    gap_index,
                    hidden_count,
                    old_start,
                    old_end,
                    new_start,
                    new_end,
                    make_gap(gap_index),
                ));
            }
        }
    }
    rows
}

/// Status text for a read-only working-copy tab (master `status_line`,
/// minus the Milestone 4 content/editing states).
fn working_status_text(tab: &DiffTab) -> String {
    // Master `status_line` branches (Milestone 4 restores the content
    // states the read-only Milestone 2 version collapsed).
    if tab.stale_model {
        "Diff outdated — save or discard to refresh.".to_string()
    } else if tab.is_dirty() {
        "Modified — unsaved.".to_string()
    } else if !tab.content_loaded {
        "Loading file...".to_string()
    } else if let Some(err) = &tab.content_error {
        err.clone()
    } else if !tab.can_edit_inline() {
        if tab.diff_lines.is_empty() {
            "No textual diff for this file.".to_string()
        } else if is_truncated_diff(&tab.diff_lines) {
            "Diff too large — opened read-only to protect the file.".to_string()
        } else if is_binary_diff(&tab.diff_lines) {
            "Binary file — opened read-only.".to_string()
        } else {
            "Opened read-only.".to_string()
        }
    } else {
        format!("{} line(s).", tab.base_lines.len())
    }
}

/// Read-only hunk header anchor row (master `hunk_anchor_row`).
fn hunk_anchor_row(line: &DiffLine) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .w_full()
        .px_2()
        .py(px(2.))
        .rounded(px(theme::RADIUS_DIFF_ROW))
        .bg(theme::hunk_background())
        .child(
            div()
                .w(px(34.))
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .child("     ".to_string()),
        )
        .child(
            div()
                .w(px(34.))
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .child("     ".to_string()),
        )
        .child(
            div()
                .w(px(14.))
                .text_center()
                .text_color(theme::status_color(crate::git::FileChangeKind::Renamed))
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child("═"),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(line.content.clone()),
        )
        .into_any_element()
}

/// Read-only removed anchor row (master `removed_anchor_row`).
/// Its `-` sign toggles the line's partial-staging selection.
fn removed_anchor_row(
    entity: &gpui::Entity<AppView>,
    tab: &DiffTab,
    line: &DiffLine,
) -> AnyElement {
    let selected = line.old_lineno.is_some_and(|n| tab.is_removed_selected(n));
    let sign_element: AnyElement = if tab.diff_mode != crate::git::DiffMode::Staged
        && let Some(old_no) = line.old_lineno
    {
        let toggle_path = tab.path.clone();
        finish_button(
            div()
                .id(format!("removed-toggle-{}-{old_no}", tab.path.display()))
                .cursor_pointer()
                .w(px(14.))
                .text_center()
                .text_color(theme::status_color(crate::git::FileChangeKind::Deleted))
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child("-"),
            false,
            theme::accent_badge_tint(),
            theme::accent_badge_tint(),
            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                view.toggle_removed_line(&toggle_path, old_no, cx);
            }),
        )
        .into_any_element()
    } else {
        div()
            .w(px(14.))
            .text_center()
            .text_color(theme::status_color(crate::git::FileChangeKind::Deleted))
            .text_size(px(theme::TEXT_SIZE_BUTTON))
            .child("-")
            .into_any_element()
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .w_full()
        .px_2()
        .py(px(2.))
        .rounded(px(theme::RADIUS_DIFF_ROW))
        .bg(if selected {
            theme::accent_badge_tint()
        } else {
            theme::removed_background()
        })
        .child(
            div()
                .w(px(34.))
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .child(gutter_no(line.old_lineno)),
        )
        .child(
            div()
                .w(px(34.))
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .child("    ".to_string()),
        )
        .child(sign_element)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(theme::text_primary())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(line.content.clone()),
        )
        .into_any_element()
}

impl AppView {
    /// Banner for repository states that need attention: in-progress
    /// merge (with complete/abort actions), other in-progress
    /// operations, and detached HEAD. Empty when nothing applies.
    fn render_repo_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(info) = self.state.repo_info.clone() else {
            return div().into_any_element();
        };
        let busy = self.state.busy;
        let entity = cx.entity();
        let conflicts = self.state.files.iter().filter(|f| f.conflicted).count();

        macro_rules! banner_button {
            ($id:expr, $label:expr, $handler:expr) => {
                finish_button(
                    div()
                        .id($id)
                        .px_2()
                        .py_1()
                        .rounded(px(theme::RADIUS_ICON_BUTTON))
                        .bg(theme::soft_button_color(false, false, busy))
                        .border_1()
                        .border_color(theme::border_color())
                        .text_color(if busy {
                            theme::text_muted()
                        } else {
                            theme::text_primary()
                        })
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .child($label),
                    busy,
                    theme::soft_button_color(true, false, busy),
                    theme::soft_button_color(false, true, busy),
                    entity_handler(entity.clone(), $handler),
                )
            };
        }

        if info.is_merging() {
            let text = if conflicts > 0 {
                format!(
                    "Merge in progress — {conflicts} conflict(s) remain. Resolve them, then complete the merge."
                )
            } else {
                "Merge in progress — all conflicts resolved; complete the merge when ready."
                    .to_string()
            };
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .w_full()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(theme::status_color(crate::git::FileChangeKind::Conflicted))
                .bg(theme::status_tint(crate::git::FileChangeKind::Conflicted))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_primary())
                        .child(text),
                )
                .child(banner_button!(
                    "banner-complete-merge",
                    "Complete merge".to_string(),
                    |view, _ev, _w, cx| {
                        view.complete_merge_pressed(cx);
                    }
                ))
                .child(banner_button!(
                    "banner-abort-merge",
                    "Abort merge".to_string(),
                    |view, _ev, w, cx| {
                        view.abort_merge_pressed(w, cx);
                    }
                ))
                .into_any_element();
        }

        if info.state != crate::git::RepoStateKind::Clean {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .w_full()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(theme::status_color(crate::git::FileChangeKind::Modified))
                .bg(theme::status_tint(crate::git::FileChangeKind::Modified))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_primary())
                        .child(format!(
                            "{} — finish or abort it in a terminal before committing here.",
                            info.state.label()
                        )),
                )
                .into_any_element();
        }

        if info.is_detached() {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .w_full()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(theme::status_color(crate::git::FileChangeKind::Modified))
                .bg(theme::status_tint(crate::git::FileChangeKind::Modified))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_primary())
                        .child(
                            "Detached HEAD — new commits are not attached to a branch and can be lost.",
                        ),
                )
                .child(banner_button!(
                    "banner-create-branch",
                    "Create branch at HEAD".to_string(),
                    |view, _ev, _w, cx| {
                        view.create_detached_branch_pressed(cx);
                    }
                ))
                .into_any_element();
        }

        div().into_any_element()
    }

    /// Right-hand repositories rail: one monogram box per repository
    /// (active entry ringed in the accent color, missing paths dimmed),
    /// with the add button pinned at the bottom. Empty while hidden.
    /// Left-click switches, drag-and-drop reorders, and right-click
    /// opens the appearance/path/removal menu for that repository.
    fn render_repository_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.repo_sidebar_open() {
            return div().into_any_element();
        }
        let entity = cx.entity();
        let mut list = div()
            .id("repo-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_2()
            .items_center()
            .p_2()
            .overflow_scroll()
            .track_scroll(&self.repo_scroll);
        for (index, repo) in self.state.repositories.iter().enumerate() {
            let is_active = self.state.active_repository.as_deref() == Some(repo.as_path());
            let exists = repo.exists();
            let appearance = self.repository_appearance(repo);
            let (background, foreground) = if exists {
                theme::repo_avatar_colors_with_override(
                    repo,
                    appearance.and_then(|pref| pref.color_index),
                )
            } else {
                (theme::disabled_surface(), theme::text_muted())
            };
            let name = repo_folder_name(repo);
            let tooltip = if exists {
                format!("{name} — {}", repo.display())
            } else {
                format!("{name} — {} (not found)", repo.display())
            };
            let click_target = repo.clone();
            let menu_target = repo.clone();
            let initials = appearance
                .and_then(|pref| pref.initials.clone())
                .unwrap_or_else(|| crate::app::state::repository_initials(repo));
            let drag_payload = RepoDragPayload { index };
            let preview_initials = initials.clone();
            let hover_background = theme::repo_avatar_hover_color(background);
            let avatar = div()
                .id(("repo-avatar", index))
                .flex()
                .items_center()
                .justify_center()
                .w(px(theme::REPO_AVATAR_SIZE))
                .h(px(theme::REPO_AVATAR_SIZE))
                .rounded(px(theme::RADIUS_AVATAR))
                .bg(background)
                .border_1()
                .border_color(if is_active {
                    theme::accent()
                } else {
                    theme::border_color()
                })
                .text_color(foreground)
                .text_size(px(theme::TEXT_SIZE_TITLE))
                .cursor_move()
                .child(initials)
                .on_mouse_down(
                    MouseButton::Left,
                    entity_handler(entity.clone(), move |view, _event, _window, _cx| {
                        view.repository_avatar_pressed();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    entity_handler(
                        entity.clone(),
                        move |view, ev: &MouseDownEvent, _window, cx| {
                            view.open_repository_menu_at(menu_target.clone(), ev.position, cx);
                        },
                    ),
                )
                .on_drag(drag_payload, move |_payload, position, _window, cx| {
                    cx.new(|_| RepoDragPreview {
                        initials: preview_initials.clone(),
                        background,
                        foreground,
                        position,
                    })
                })
                .drag_over::<RepoDragPayload>(move |style, _payload, _window, _cx| {
                    style.bg(hover_background).border_color(theme::accent())
                })
                .on_drop(entity_handler(
                    entity.clone(),
                    move |view, payload: &RepoDragPayload, _window, cx| {
                        view.repository_dropped(payload.index, index, cx);
                    },
                ));
            let avatar = finish_button(
                avatar,
                false,
                theme::repo_avatar_hover_color(background),
                theme::repo_avatar_pressed_color(background),
                entity_handler(entity.clone(), move |view, _event, window, cx| {
                    view.request_repository_switch(click_target.clone(), window, cx);
                }),
            );
            list = list.child(with_button_tooltip(avatar, &tooltip));
        }
        let add_button = finish_button(
            div()
                .id("add-repository")
                .flex()
                .items_center()
                .justify_center()
                .w(px(theme::REPO_AVATAR_SIZE))
                .h(px(theme::REPO_AVATAR_SIZE))
                .rounded(px(theme::RADIUS_AVATAR))
                .bg(theme::soft_button_color(false, false, false))
                .border_1()
                .border_color(theme::border_color())
                .text_color(theme::text_primary())
                .text_size(px(theme::TEXT_SIZE_TITLE))
                .child("+"),
            false,
            theme::soft_button_color(true, false, false),
            theme::soft_button_color(false, true, false),
            cx.listener(Self::on_open_clicked),
        );
        div()
            .flex()
            .flex_col()
            .w(px(theme::REPO_SIDEBAR_WIDTH))
            .h_full()
            .min_h_0()
            .border_l_1()
            .border_color(theme::border_color())
            .bg(theme::repo_sidebar_background())
            .child(list)
            .child(
                div()
                    .flex()
                    .justify_center()
                    .p_2()
                    .border_t_1()
                    .border_color(theme::border_color())
                    .child(with_button_tooltip(add_button, "Add repository...")),
            )
            .into_any_element()
    }

    fn render_commit_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let staged = self.state.staged_count();
        let can_commit = self.state.can_commit();
        let busy = self.state.busy;
        let amending = self.state.amending;
        let commit_label = if amending {
            if staged > 0 {
                format!("Amend ({staged})")
            } else {
                "Amend".to_string()
            }
        } else if staged > 0 {
            format!("Commit ({staged})")
        } else {
            "Commit".to_string()
        };
        let detached = self
            .state
            .repo_info
            .as_ref()
            .is_some_and(|info| info.is_detached());
        let has_conflicts = self.state.has_conflicts();
        let sign_off_on = self.state.sign_off;
        let sign_on = self.state.effective_sign().unwrap_or(false);
        let commit_bg = if can_commit {
            theme::primary_button_color(false, false, false)
        } else {
            theme::primary_button_color(false, false, true)
        };
        let entity = cx.entity();

        // Secondary-actions menu (master commit_panel): Stash changes,
        // Pop stash (each with a `>` redirect to its overlay) and the
        // two-step Discard all. Rendered inline below the split button
        // (master floats it; GPUI inline expansion keeps the same
        // open/close/Esc/click-outside semantics without anchoring).
        let menu = if self.state.commit_options_open {
            div()
                .id("commit-options-menu")
                .flex()
                .flex_col()
                .gap_1()
                .w_full()
                .p(px(theme::SPACE_MENU_COMPACT))
                .rounded(px(theme::RADIUS_MENU))
                .bg(theme::context_menu_surface())
                .border_1()
                .border_color(theme::border_color())
                // Clicks on the menu interior (padding, gaps) must not
                // bubble to the root click-outside handler and close the
                // menu; item handlers run first and close it themselves
                // where their semantics require it.
                .on_click(|_event, _window, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .w_full()
                        .child(commit_menu_button(
                            "stash-changes-menu",
                            "Stash changes".to_string(),
                            false,
                            busy,
                            CommitMenuButtonWidth::Flex,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.stash_pressed(cx);
                            }),
                        ))
                        .child(commit_menu_button(
                            "stash-editor-open",
                            "›".to_string(),
                            false,
                            busy,
                            CommitMenuButtonWidth::Redirect,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.open_stash_editor_pressed(cx);
                            }),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .w_full()
                        .child(commit_menu_button(
                            "pop-stash-menu",
                            "Pop stash".to_string(),
                            false,
                            busy,
                            CommitMenuButtonWidth::Flex,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.pop_stash_pressed(cx);
                            }),
                        ))
                        .child(commit_menu_button(
                            "stash-list-open",
                            "›".to_string(),
                            false,
                            busy,
                            CommitMenuButtonWidth::Redirect,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.open_stash_list_pressed(cx);
                            }),
                        )),
                )
                .child(commit_menu_button(
                    "discard-all-menu",
                    "Discard all changes".to_string(),
                    true,
                    busy,
                    CommitMenuButtonWidth::Full,
                    entity_handler(entity.clone(), |view, _ev, w, cx| {
                        view.discard_all_pressed(w, cx);
                    }),
                ))
                .child(commit_menu_button(
                    "amend-menu",
                    if amending {
                        "Cancel amend".to_string()
                    } else {
                        "Amend last commit…".to_string()
                    },
                    false,
                    busy,
                    CommitMenuButtonWidth::Full,
                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                        if view.state.amending {
                            view.cancel_amend_pressed(cx);
                        } else {
                            view.amend_pressed(cx);
                        }
                    }),
                ))
                .child(commit_menu_button(
                    "soft-undo-menu",
                    "Soft undo last commit".to_string(),
                    false,
                    busy,
                    CommitMenuButtonWidth::Full,
                    entity_handler(entity.clone(), |view, _ev, w, cx| {
                        view.soft_undo_pressed(w, cx);
                    }),
                ))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let chevron = if self.state.commit_options_open {
            "\u{25B4}"
        } else {
            "\u{25BE}"
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p(px(theme::SPACE_CARD_COMPACT))
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface_raised())
            .border_1()
            .border_color(theme::border_color())
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_TITLE))
                    .text_color(theme::text_primary())
                    .child("Commit message"),
            )
            .child(self.title_input.clone())
            .child(self.body_input.clone())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .w_full()
                    .child(finish_button(
                        div()
                            .id("signoff-toggle")
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_ICON_BUTTON))
                            .bg(if sign_off_on {
                                theme::accent()
                            } else {
                                theme::soft_button_color(false, false, false)
                            })
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(if sign_off_on {
                                theme::text_on_light_accent()
                            } else {
                                theme::text_primary()
                            })
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .child(if sign_off_on {
                                "✓ Signed-off".to_string()
                            } else {
                                "Signed-off".to_string()
                            }),
                        false,
                        theme::accent_hover(),
                        theme::accent_pressed(),
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.toggle_sign_off_pressed(cx);
                        }),
                    ))
                    .child(finish_button(
                        div()
                            .id("sign-toggle")
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_ICON_BUTTON))
                            .bg(if sign_on {
                                theme::accent()
                            } else {
                                theme::soft_button_color(false, false, false)
                            })
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(if sign_on {
                                theme::text_on_light_accent()
                            } else {
                                theme::text_primary()
                            })
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .child(if sign_on {
                                "✓ Sign".to_string()
                            } else {
                                "Sign".to_string()
                            }),
                        false,
                        theme::accent_hover(),
                        theme::accent_pressed(),
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.toggle_sign_pressed(cx);
                        }),
                    )),
            )
            .when(amending, |this| {
                this.child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::accent())
                        .child(
                            "Amending HEAD: this commit replaces the last one, keeping its author.",
                        ),
                )
            })
            .when(detached && !amending, |this| {
                this.child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::status_color(crate::git::FileChangeKind::Modified))
                        .child("Detached HEAD: new commits are not attached to any branch."),
                )
            })
            .when(has_conflicts, |this| {
                this.child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::status_color(crate::git::FileChangeKind::Conflicted))
                        .child("Unresolved conflicts block committing."),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .w_full()
                    .child(finish_button(
                        div()
                            .id("commit-button")
                            .flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .text_center()
                            .h(px(theme::BUTTON_HEIGHT_PRIMARY))
                            .px_3()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(commit_bg)
                            .text_color(if can_commit {
                                theme::text_on_light_accent()
                            } else {
                                theme::text_muted()
                            })
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .child(commit_label),
                        !can_commit,
                        theme::primary_button_color(true, false, false),
                        theme::primary_button_color(false, true, false),
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.commit_pressed(cx);
                        }),
                    ))
                    .child(finish_button(
                        div()
                            .id("commit-options-toggle")
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(theme::BUTTON_WIDTH_SPLIT_TOGGLE))
                            .h(px(theme::BUTTON_HEIGHT_PRIMARY))
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(if self.state.commit_options_open {
                                theme::accent()
                            } else {
                                theme::accent_split_idle()
                            })
                            .text_color(theme::text_on_light_accent())
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .child(chevron),
                        false,
                        theme::accent_hover(),
                        theme::accent_pressed(),
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.commit_options_toggled_pressed(cx);
                        }),
                    )),
            )
            .child(menu)
            .into_any_element()
    }

    fn stat_row(label: &str, value: String, color: gpui::Rgba) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .w_full()
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child(label.to_string()),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(color)
                    .child(value),
            )
            .into_any_element()
    }

    fn render_stats_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let entity = cx.entity();
        let primary = theme::text_primary();
        let mut rows: Vec<AnyElement> = Vec::new();
        match (
            self.state.changes_stats.as_ref(),
            self.state.changes_stats_loading,
            self.state.changes_stats_error.as_deref(),
        ) {
            (Some(stats), _, _) => {
                rows.push(Self::stat_row(
                    "Changed files",
                    stats.files_changed.to_string(),
                    primary,
                ));
                rows.push(Self::stat_row(
                    "Added lines",
                    format!("+{}", stats.added_lines),
                    theme::status_color(crate::git::FileChangeKind::Added),
                ));
                rows.push(Self::stat_row(
                    "Removed lines",
                    format!("-{}", stats.removed_lines),
                    theme::status_color(crate::git::FileChangeKind::Deleted),
                ));
                rows.push(Self::stat_row(
                    "Staged files",
                    stats.staged_files.to_string(),
                    primary,
                ));
                rows.push(Self::stat_row(
                    "Unstaged files",
                    stats.unstaged_files.to_string(),
                    primary,
                ));
                if stats.truncated {
                    rows.push(
                        div()
                            .text_size(px(theme::TEXT_SIZE_BADGE))
                            .text_color(theme::text_muted())
                            .child("Counts capped for large files.")
                            .into_any_element(),
                    );
                }
            }
            (None, true, _) => rows.push(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child("Calculating…")
                    .into_any_element(),
            ),
            (None, false, Some(err)) => {
                rows.push(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_primary())
                        .child("Failed to load statistics.")
                        .into_any_element(),
                );
                rows.push(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BADGE))
                        .text_color(theme::text_muted())
                        .child(err.to_string())
                        .into_any_element(),
                );
            }
            (None, false, None) => rows.push(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child("Calculating…")
                    .into_any_element(),
            ),
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .w(px(theme::CHANGES_STATS_CARD_WIDTH))
            .p_2()
            .rounded(px(theme::RADIUS_INPUT))
            .bg(theme::tooltip_background())
            .border_1()
            .border_color(theme::border_color())
            .on_mouse_move(entity_handler(entity.clone(), |view, _ev, _w, cx| {
                view.stats_card_hover_changed(true, cx);
            }))
            .on_mouse_exit(entity_handler(entity.clone(), |view, _ev, _w, cx| {
                view.stats_card_hover_changed(false, cx);
            }))
            .children(rows)
            .into_any_element()
    }

    fn render_changes(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.state.busy;
        let files_empty = self.state.files.is_empty();
        let entity = cx.entity();

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .w_full()
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_TITLE))
                    .text_color(theme::text_primary())
                    .child("Changes"),
            )
            .child(finish_button(
                div()
                    .id("changes-info")
                    .on_hover(entity_handler(entity.clone(), |view, hovered, w, cx| {
                        view.stats_button_hover_changed(*hovered, w, cx);
                    }))
                    .on_mouse_move(entity_handler(entity.clone(), |view, ev, _w, _cx| {
                        view.stats_button_mouse_moved(ev);
                    }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(theme::ICON_BUTTON_SIZE))
                    .h(px(theme::ICON_BUTTON_SIZE))
                    .rounded(px(theme::RADIUS_ICON_BUTTON))
                    .bg(theme::soft_button_color(false, false, false))
                    .border_1()
                    .border_color(theme::border_color())
                    .text_color(theme::text_primary())
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .child("i"),
                false,
                theme::soft_button_color(true, false, false),
                theme::soft_button_color(false, true, false),
                entity_handler(entity.clone(), |view, _ev, w, cx| {
                    view.stats_button_clicked(w, cx);
                }),
            ))
            .child(div().flex_1())
            .child(finish_soft_button(
                soft_labeled_button("stage-all", "Stage all".to_string(), busy || files_empty),
                busy || files_empty,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.stage_all_pressed(false, cx);
                }),
            ))
            .child(finish_soft_button(
                soft_labeled_button(
                    "unstage-all",
                    "Unstage all".to_string(),
                    busy || files_empty,
                ),
                busy || files_empty,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.stage_all_pressed(true, cx);
                }),
            ))
            .child(
                with_button_tooltip(
                    finish_button(
                        refresh_icon_button("refresh-status", busy),
                        busy,
                        theme::soft_button_color(true, false, busy),
                        theme::soft_button_color(false, true, busy),
                        cx.listener(Self::on_refresh_status_clicked),
                    ),
                    "Refresh status",
                )
                .into_any_element(),
            );

        let mut column = div().flex().flex_col().gap_1().w_full().child(header);

        if files_empty {
            column = column.child(
                div()
                    .p_3()
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .text_color(theme::text_muted())
                            .child(match &self.state.repo_error {
                                Some(err) => format!("Cannot load repository: {err}"),
                                None => "No changes detected.".to_string(),
                            }),
                    ),
            );
        }

        let mut rows: Vec<AnyElement> = Vec::new();
        for file in self.state.files.iter() {
            let kind = file.kind;
            // Per-button owned snapshots: handlers act on this exact entry
            // even if a poll reorders the list before dispatch.
            let stage_entry = file.clone();
            let unstage_entry = file.clone();
            let discard_entry = file.clone();
            let open_entry = file.clone();
            let mut actions = div().flex().flex_row().gap_1();
            // Conflicted entries always offer Stage: after editing the
            // file it marks the conflict resolved.
            if file.unstaged || file.conflicted {
                actions = actions.child(
                    with_button_tooltip(
                        finish_button(
                            div()
                                .id(format!("stage-file-{}", file.path.display()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(theme::ICON_BUTTON_SIZE))
                                .h(px(theme::ICON_BUTTON_SIZE))
                                .rounded(px(theme::RADIUS_ICON_BUTTON))
                                .bg(theme::soft_button_color(false, false, busy))
                                .border_1()
                                .border_color(theme::border_color())
                                .text_color(if busy {
                                    theme::text_muted()
                                } else {
                                    theme::text_primary()
                                })
                                .text_size(px(theme::TEXT_SIZE_TITLE))
                                .child("+"),
                            busy,
                            theme::soft_button_color(true, false, busy),
                            theme::soft_button_color(false, true, busy),
                            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                view.stage_file_at(&stage_entry, cx);
                            }),
                        ),
                        if file.conflicted {
                            "Stage (mark resolved)"
                        } else {
                            "Stage"
                        },
                    )
                    .into_any_element(),
                );
            }
            if file.staged {
                actions = actions.child(
                    with_button_tooltip(
                        finish_button(
                            div()
                                .id(format!("unstage-file-{}", file.path.display()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(theme::ICON_BUTTON_SIZE))
                                .h(px(theme::ICON_BUTTON_SIZE))
                                .rounded(px(theme::RADIUS_ICON_BUTTON))
                                .bg(theme::soft_button_color(false, false, busy))
                                .border_1()
                                .border_color(theme::border_color())
                                .text_color(if busy {
                                    theme::text_muted()
                                } else {
                                    theme::text_primary()
                                })
                                .text_size(px(theme::TEXT_SIZE_TITLE))
                                .child("\u{2212}"),
                            busy,
                            theme::soft_button_color(true, false, busy),
                            theme::soft_button_color(false, true, busy),
                            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                view.unstage_file_at(&unstage_entry, cx);
                            }),
                        ),
                        "Unstage",
                    )
                    .into_any_element(),
                );
            }
            let (discard_label, discard_tip) = ("\u{d7}", "Discard changes");
            actions = actions.child(
                with_button_tooltip(
                    finish_button(
                        div()
                            .id(format!("discard-file-{}", file.path.display()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(theme::ICON_BUTTON_SIZE))
                            .h(px(theme::ICON_BUTTON_SIZE))
                            .rounded(px(theme::RADIUS_ICON_BUTTON))
                            .bg(theme::danger_button_color(false, false, busy))
                            .border_1()
                            .border_color(theme::danger_button_border())
                            .text_color(theme::danger_button_text(false, false, busy))
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .child(discard_label),
                        busy,
                        theme::danger_button_color(true, false, busy),
                        theme::danger_button_color(false, true, busy),
                        entity_handler(entity.clone(), move |view, _ev, w, cx| {
                            view.discard_file_at(&discard_entry, w, cx);
                        }),
                    ),
                    discard_tip,
                )
                .into_any_element(),
            );

            let staged_marker_color = if file.staged {
                theme::status_color(crate::git::FileChangeKind::Added)
            } else {
                theme::text_muted()
            };
            rows.push(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .w_full()
                    .h(px(theme::CHANGES_ROW_HEIGHT))
                    .px_2()
                    .py_1()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(
                        div()
                            .px_1()
                            .rounded(px(theme::RADIUS_BADGE))
                            .bg(theme::status_tint(kind))
                            .border_1()
                            .border_color(theme::status_color(kind))
                            .text_color(theme::status_color(kind))
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .child(format!(" {} ", kind.code())),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .text_color(staged_marker_color)
                            .child(if file.staged { "●" } else { "○" }),
                    )
                    .child(
                        div()
                            .id(format!("open-file-{}", file.path.display()))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .cursor_pointer()
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .text_color(theme::text_primary())
                            .on_click(entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                view.open_file(open_entry.clone(), cx);
                            }))
                            .child(file_path_label(file)),
                    )
                    .child(actions)
                    .into_any_element(),
            );
        }
        // Past five files the list scrolls in its own viewport (the
        // header above stays fixed) with a visible scrollbar; at five
        // or fewer it renders at its natural height with no scrollbar.
        // The inner viewport stops scroll-event propagation so wheel
        // gestures over the list never move the outer left pane.
        if !files_empty {
            let file_list: AnyElement = if self.state.files.len() > theme::CHANGES_VISIBLE_ROWS {
                let viewport_height = theme::CHANGES_MAX_HEIGHT;
                let content_height = changes_content_height(self.state.files.len());
                let scroll_offset_y = f32::from(self.changes_scroll.offset().y);
                let (thumb_height, thumb_top) =
                    scrollbar_geometry(viewport_height, content_height, scroll_offset_y);
                let scroll_view = div()
                    .id("changes-file-list")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .max_h(px(viewport_height))
                    .overflow_y_scroll()
                    .scrollbar_width(px(theme::SCROLLBAR_WIDTH))
                    .track_scroll(&self.changes_scroll)
                    .on_scroll(|_event, _window, cx| {
                        cx.stop_propagation();
                    })
                    .children(rows);
                let drag_move = move |view: &mut Self,
                                      ev: &MouseMoveEvent,
                                      _window: &mut Window,
                                      cx: &mut Context<Self>| {
                    let Some(drag) = view.changes_scroll_drag else {
                        return;
                    };
                    let viewport_height = theme::CHANGES_MAX_HEIGHT;
                    let content_height = changes_content_height(view.state.files.len());
                    let max_offset = (content_height - viewport_height).max(0.0);
                    let scale = if viewport_height > 0.0 {
                        content_height / viewport_height
                    } else {
                        1.0
                    };
                    let delta = (f32::from(ev.position.y) - drag.start_y) * scale;
                    let new_offset = (drag.start_offset + delta).clamp(0.0, max_offset);
                    view.changes_scroll
                        .set_offset(Point::new(px(0.0), px(-new_offset)));
                    cx.notify();
                };
                div()
                    .id("changes-file-list-viewport")
                    .relative()
                    .w_full()
                    .on_mouse_move(entity_handler(entity.clone(), drag_move))
                    .on_mouse_up(
                        MouseButton::Left,
                        entity_handler(
                            entity.clone(),
                            |view: &mut Self,
                             _ev: &MouseUpEvent,
                             _window: &mut Window,
                             cx: &mut Context<Self>| {
                                if view.changes_scroll_drag.is_some() {
                                    view.changes_scroll_drag = None;
                                    cx.notify();
                                }
                            },
                        ),
                    )
                    .child(scroll_view)
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(px(theme::SCROLLBAR_WIDTH))
                            .rounded(px(theme::RADIUS_ICON_BUTTON))
                            .bg(theme::scrollbar_track_color())
                            .child(
                                div()
                                    .id("changes-scroll-thumb")
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .top(px(thumb_top))
                                    .h(px(thumb_height))
                                    .rounded(px(theme::RADIUS_ICON_BUTTON))
                                    .bg(theme::scrollbar_thumb_color())
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        entity_handler(
                                            entity.clone(),
                                            |view: &mut Self,
                                             ev: &MouseDownEvent,
                                             _window: &mut Window,
                                             _cx: &mut Context<Self>| {
                                                view.changes_scroll_drag =
                                                    Some(ScrollThumbDrag {
                                                        start_y: f32::from(ev.position.y),
                                                        start_offset: -f32::from(
                                                            view.changes_scroll.offset().y,
                                                        ),
                                                    });
                                            },
                                        ),
                                    ),
                            ),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .children(rows)
                    .into_any_element()
            };
            column = column.child(file_list);
        }

        div()
            .flex()
            .flex_col()
            .p_3()
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface_raised())
            .border_1()
            .border_color(theme::border_color())
            .child(column)
            .into_any_element()
    }

    fn render_history_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.state.busy;
        let entity = cx.entity();
        let selected_oid = self.state.active_history_oid().map(|s| s.to_string());

        let mut column = div().flex().flex_col().gap_1().w_full().child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .w_full()
                .child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_TITLE))
                        .text_color(theme::text_primary())
                        .child(format!("History ({})", self.state.history.len())),
                )
                .child(div().flex_1())
                .child(
                    with_button_tooltip(
                        finish_button(
                            refresh_icon_button("refresh-history", busy),
                            busy,
                            theme::soft_button_color(true, false, busy),
                            theme::soft_button_color(false, true, busy),
                            cx.listener(Self::on_refresh_history_clicked),
                        ),
                        "Refresh history",
                    )
                    .into_any_element(),
                ),
        );

        if self.state.history.is_empty() {
            column = column.child(
                div()
                    .p_3()
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .text_color(theme::text_muted())
                            .child("No commits yet."),
                    ),
            );
        } else {
            let mut rows: Vec<AnyElement> = Vec::new();
            for commit in self.state.history.iter() {
                let selected = selected_oid.as_deref() == Some(commit.id.as_str());
                let oid = commit.id.clone();
                let oid_right = oid.clone();
                rows.push(
                    div()
                        .id(format!("history-row-{oid}"))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .w_full()
                        .h(px(theme::HISTORY_ROW_HEIGHT))
                        .p_2()
                        .rounded(px(theme::RADIUS_BUTTON))
                        .bg(if selected {
                            theme::tab_active_color()
                        } else {
                            theme::soft_button_color(false, false, false)
                        })
                        .border_1()
                        .border_color(if selected {
                            theme::accent()
                        } else {
                            theme::border_color()
                        })
                        .cursor_pointer()
                        .hover(|this| {
                            this.bg(if selected {
                                theme::tab_active_color()
                            } else {
                                theme::soft_button_color(true, false, false)
                            })
                        })
                        .on_mouse_move(entity_handler(
                            entity.clone(),
                            |view, ev: &MouseMoveEvent, _w, _cx| {
                                view.state.last_cursor = Some(ev.position);
                            },
                        ))
                        .on_click(entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                            view.history_clicked(oid.clone(), cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            entity_handler(
                                entity.clone(),
                                move |view, ev: &MouseDownEvent, _w, cx| {
                                    view.open_history_menu_at(oid_right.clone(), ev.position, cx);
                                },
                            ),
                        )
                        .child(
                            div()
                                .px_1()
                                .rounded(px(theme::RADIUS_BADGE))
                                .bg(theme::accent_badge_tint())
                                .border_1()
                                .border_color(theme::accent())
                                .text_color(theme::accent_badge_text())
                                .text_size(px(theme::TEXT_SIZE_BADGE))
                                .child(commit.short_id.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(theme::TEXT_SIZE_BODY))
                                        .text_color(theme::text_primary())
                                        .child(commit.title.clone()),
                                )
                                .child(
                                    div()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(theme::TEXT_SIZE_BADGE))
                                        .text_color(theme::text_muted())
                                        .child(format!(
                                            "{} • {}",
                                            commit.author,
                                            relative_time(commit.timestamp)
                                        )),
                                ),
                        )
                        .into_any_element(),
                );
            }
            // Past ten commits the list scrolls in its own viewport
            // (the header above and Load more below stay fixed) with a
            // visible scrollbar; at ten or fewer it renders at its
            // natural height with no scrollbar. Mirrors the Changes
            // list: the inner viewport stops scroll-event propagation
            // so wheel gestures never move the outer left pane.
            let history_list: AnyElement = if self.state.history.len() > theme::HISTORY_VISIBLE_ROWS
            {
                let viewport_height = theme::HISTORY_MAX_HEIGHT;
                let content_height = history_content_height(self.state.history.len());
                let scroll_offset_y = f32::from(self.history_scroll.offset().y);
                let (thumb_height, thumb_top) =
                    scrollbar_geometry(viewport_height, content_height, scroll_offset_y);
                let scroll_view = div()
                    .id("history-list")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .max_h(px(viewport_height))
                    .overflow_y_scroll()
                    .scrollbar_width(px(theme::SCROLLBAR_WIDTH))
                    .track_scroll(&self.history_scroll)
                    .on_scroll(|_event, _window, cx| {
                        cx.stop_propagation();
                    })
                    .children(rows);
                let drag_move = move |view: &mut Self,
                                      ev: &MouseMoveEvent,
                                      _window: &mut Window,
                                      cx: &mut Context<Self>| {
                    let Some(drag) = view.history_scroll_drag else {
                        return;
                    };
                    let viewport_height = theme::HISTORY_MAX_HEIGHT;
                    let content_height = history_content_height(view.state.history.len());
                    let max_offset = (content_height - viewport_height).max(0.0);
                    let scale = if viewport_height > 0.0 {
                        content_height / viewport_height
                    } else {
                        1.0
                    };
                    let delta = (f32::from(ev.position.y) - drag.start_y) * scale;
                    let new_offset = (drag.start_offset + delta).clamp(0.0, max_offset);
                    view.history_scroll
                        .set_offset(Point::new(px(0.0), px(-new_offset)));
                    cx.notify();
                };
                div()
                        .id("history-list-viewport")
                        .relative()
                        .w_full()
                        .on_mouse_move(entity_handler(entity.clone(), drag_move))
                        .on_mouse_up(
                            MouseButton::Left,
                            entity_handler(
                                entity.clone(),
                                |view: &mut Self,
                                 _ev: &MouseUpEvent,
                                 _window: &mut Window,
                                 cx: &mut Context<Self>| {
                                    if view.history_scroll_drag.is_some() {
                                        view.history_scroll_drag = None;
                                        cx.notify();
                                    }
                                },
                            ),
                        )
                        .child(scroll_view)
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .right_0()
                                .bottom_0()
                                .w(px(theme::SCROLLBAR_WIDTH))
                                .rounded(px(theme::RADIUS_ICON_BUTTON))
                                .bg(theme::scrollbar_track_color())
                                .child(
                                    div()
                                        .id("history-scroll-thumb")
                                        .absolute()
                                        .left_0()
                                        .right_0()
                                        .top(px(thumb_top))
                                        .h(px(thumb_height))
                                        .rounded(px(theme::RADIUS_ICON_BUTTON))
                                        .bg(theme::scrollbar_thumb_color())
                                        .cursor_pointer()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            entity_handler(
                                                entity.clone(),
                                                |view: &mut Self,
                                                 ev: &MouseDownEvent,
                                                 _window: &mut Window,
                                                 _cx: &mut Context<Self>| {
                                                    view.history_scroll_drag = Some(
                                                        ScrollThumbDrag {
                                                            start_y: f32::from(ev.position.y),
                                                            start_offset: -f32::from(
                                                                view.history_scroll.offset().y,
                                                            ),
                                                        },
                                                    );
                                                },
                                            ),
                                        ),
                                ),
                        )
                        .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .children(rows)
                    .into_any_element()
            };
            column = column.child(history_list);
            column = column.child(div().flex().flex_row().child(finish_soft_button(
                soft_labeled_button("load-more-history", "Load more".to_string(), busy),
                busy,
                cx.listener(Self::on_load_more_history_clicked),
            )));
        }

        div()
            .flex()
            .flex_col()
            .p_3()
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface_raised())
            .border_1()
            .border_color(theme::border_color())
            .child(column)
            .into_any_element()
    }

    fn on_load_more_history_clicked(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_more_history(cx);
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.state.tabs.is_empty() && self.state.history_tabs.is_empty() {
            return div().into_any_element();
        }
        let entity = cx.entity();
        let mut bar = div()
            .id("tab-bar")
            .flex()
            .flex_row()
            .gap_1()
            .w_full()
            .overflow_scroll();

        for (index, tab) in self.state.tabs.iter().enumerate() {
            let is_active =
                self.state.active_history_tab.is_none() && Some(index) == self.state.active_tab;
            let label = if is_active {
                format!("● {}", tab.title())
            } else {
                tab.title()
            };
            let tab_path = tab.path.clone();
            let tab_path_close = tab_path.clone();
            bar = bar.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(finish_button(
                        div()
                            .id(format!("tab-{}", tab_path.display()))
                            .px_1()
                            .py_1()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(if is_active {
                                theme::tab_active_color()
                            } else {
                                theme::soft_button_color(false, false, false)
                            })
                            .text_color(if is_active {
                                theme::text_primary()
                            } else {
                                theme::text_muted()
                            })
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .child(label),
                        false,
                        if is_active {
                            theme::tab_active_color()
                        } else {
                            theme::soft_button_color(true, false, false)
                        },
                        if is_active {
                            theme::tab_active_color()
                        } else {
                            theme::soft_button_color(false, true, false)
                        },
                        entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                            view.select_tab(&tab_path, cx);
                        }),
                    ))
                    .child(
                        with_button_tooltip(
                            finish_button(
                                div()
                                    .id(format!("close-tab-{}", tab_path_close.display()))
                                    .px_1()
                                    .py_1()
                                    .rounded(px(theme::RADIUS_ICON_BUTTON))
                                    .text_color(theme::text_muted())
                                    .text_size(px(theme::TEXT_SIZE_BODY))
                                    .child("×"),
                                false,
                                theme::soft_button_color(true, false, false),
                                theme::soft_button_color(false, true, false),
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.close_tab(&tab_path_close, cx);
                                }),
                            ),
                            "Close",
                        )
                        .into_any_element(),
                    ),
            );
        }
        for (index, tab) in self.state.history_tabs.iter().enumerate() {
            let is_active = Some(index) == self.state.active_history_tab;
            let title = tab.tab_title();
            let label = if is_active {
                format!("● {title}")
            } else {
                title
            };
            let tab_oid = tab.oid().to_string();
            let tab_oid_close = tab_oid.clone();
            bar = bar.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(finish_button(
                        div()
                            .id(format!("history-tab-{tab_oid}"))
                            .px_1()
                            .py_1()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(if is_active {
                                theme::tab_active_color()
                            } else {
                                theme::soft_button_color(false, false, false)
                            })
                            .text_color(if is_active {
                                theme::text_primary()
                            } else {
                                theme::text_muted()
                            })
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .child(label),
                        false,
                        if is_active {
                            theme::tab_active_color()
                        } else {
                            theme::soft_button_color(true, false, false)
                        },
                        if is_active {
                            theme::tab_active_color()
                        } else {
                            theme::soft_button_color(false, true, false)
                        },
                        entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                            view.select_history_tab(&tab_oid, cx);
                        }),
                    ))
                    .child(
                        with_button_tooltip(
                            finish_button(
                                div()
                                    .id(format!("close-history-tab-{tab_oid_close}"))
                                    .px_1()
                                    .py_1()
                                    .rounded(px(theme::RADIUS_ICON_BUTTON))
                                    .text_color(theme::text_muted())
                                    .text_size(px(theme::TEXT_SIZE_BODY))
                                    .child("×"),
                                false,
                                theme::soft_button_color(true, false, false),
                                theme::soft_button_color(false, true, false),
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.close_history_tab(&tab_oid_close, cx);
                                }),
                            ),
                            "Close",
                        )
                        .into_any_element(),
                    ),
            );
        }
        bar.into_any_element()
    }

    /// Editable (or read-only fallback) base-file row.
    fn render_file_row(
        &self,
        entity: &gpui::Entity<AppView>,
        tab: &DiffTab,
        base_idx: usize,
    ) -> AnyElement {
        let key = RowKey::Base(base_idx);
        let added = tab.added_lines.contains(&base_idx);
        let edited = tab.line_overrides.contains_key(&base_idx);
        let old_no = tab.old_linenos.get(base_idx).copied().flatten();
        let new_no = u32::try_from(base_idx.saturating_add(1)).ok();
        let selected = new_no.is_some_and(|n| tab.is_added_selected(n));
        let sign_color = if edited || selected {
            theme::accent()
        } else if added {
            theme::status_color(crate::git::FileChangeKind::Added)
        } else {
            theme::text_muted()
        };
        // The +/- sign toggles this added line's partial-staging
        // selection (click again to deselect).
        let sign_element: AnyElement = if added
            && tab.diff_mode != crate::git::DiffMode::Staged
            && let Some(new_no) = new_no
        {
            let toggle_path = tab.path.clone();
            finish_button(
                div()
                    .id(format!("line-toggle-{}-{new_no}", tab.path.display()))
                    .cursor_pointer()
                    .w(px(14.))
                    .text_center()
                    .text_color(sign_color)
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .child("+"),
                false,
                theme::accent_badge_tint(),
                theme::accent_badge_tint(),
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.toggle_added_line(&toggle_path, new_no, cx);
                }),
            )
            .into_any_element()
        } else {
            div()
                .w(px(14.))
                .text_center()
                .text_color(sign_color)
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(if added { "+" } else { " " }.to_string())
                .into_any_element()
        };
        let editor_cell = match self.row_editors.get(&(tab.path.clone(), key)) {
            Some(entity) => div()
                .flex_1()
                .min_w_0()
                .child(entity.clone())
                .into_any_element(),
            None => div()
                .flex_1()
                .min_w_0()
                .text_color(theme::text_primary())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(tab.row_text(key))
                .into_any_element(),
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .w_full()
            .px_2()
            .py(px(2.))
            .rounded(px(theme::RADIUS_DIFF_ROW))
            .when(added, |this| this.bg(theme::added_background()))
            .when(selected, |this| this.bg(theme::accent_badge_tint()))
            .child(
                div()
                    .w(px(34.))
                    .text_color(theme::text_muted())
                    .text_size(px(theme::TEXT_SIZE_BADGE))
                    .child(gutter_no(old_no)),
            )
            .child(
                div()
                    .w(px(34.))
                    .text_color(theme::text_muted())
                    .text_size(px(theme::TEXT_SIZE_BADGE))
                    .child(gutter_no(new_no)),
            )
            .child(sign_element)
            .child(editor_cell)
            .into_any_element()
    }

    /// Editable (or read-only fallback) inserted row.
    fn render_extra_row(&self, tab: &DiffTab, anchor: usize, id: u32) -> AnyElement {
        let key = RowKey::Extra { anchor, id };
        let editor_cell = match self.row_editors.get(&(tab.path.clone(), key)) {
            Some(entity) => div()
                .flex_1()
                .min_w_0()
                .child(entity.clone())
                .into_any_element(),
            None => div()
                .flex_1()
                .min_w_0()
                .text_color(theme::text_primary())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(tab.row_text(key))
                .into_any_element(),
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .w_full()
            .px_2()
            .py(px(2.))
            .rounded(px(theme::RADIUS_DIFF_ROW))
            .bg(theme::added_background())
            .child(
                div()
                    .w(px(34.))
                    .text_color(theme::text_muted())
                    .text_size(px(theme::TEXT_SIZE_BADGE))
                    .child("    ".to_string()),
            )
            .child(
                div()
                    .w(px(34.))
                    .text_color(theme::text_muted())
                    .text_size(px(theme::TEXT_SIZE_BADGE))
                    .child(" +++".to_string()),
            )
            .child(
                div()
                    .w(px(14.))
                    .text_center()
                    .text_color(theme::status_color(crate::git::FileChangeKind::Added))
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .child("+"),
            )
            .child(editor_cell)
            .into_any_element()
    }

    fn render_working_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let active = self.state.active_tab;
        let tab = active.and_then(|i| self.state.tabs.get(i));
        let Some(tab) = tab else {
            return div()
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .p_3()
                .rounded(px(theme::RADIUS_CARD))
                .bg(theme::surface_raised())
                .border_1()
                .border_color(theme::border_color())
                .child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .text_color(theme::text_muted())
                        .child(match &self.state.repo_error {
                    Some(err) => format!(
                        "Cannot load this repository: {err}\nUse Open repo... to pick a repository."
                    ),
                    None => "Select a file to preview its diff.".to_string(),
                }),
                )
                .into_any_element();
        };
        let entry = self.state.files.iter().find(|f| f.path == tab.path);
        let old_path = entry.and_then(|f| f.old_path()).map(|p| p.to_path_buf());
        let path_label = match old_path.as_deref() {
            Some(old) => format!("{} → {}", old.display(), tab.path.display()),
            None => tab.path.to_string_lossy().into_owned(),
        };
        let dirty = tab.is_dirty();
        let busy = self.state.busy;
        let staged = entry.is_some_and(|f| f.staged);
        let unstaged = entry.is_some_and(|f| f.unstaged);
        let inline_items = build_inline_items(tab);
        let all_expanded = !inline_items
            .iter()
            .any(|item| matches!(item, InlineItem::Gap { .. }));
        // Collapsible total in the inline layout: gaps still collapsed
        // in this layout plus the ones already expanded (their indexes
        // stay in `expanded_gaps`), so Collapse all stays reachable.
        let collapsible_gaps = inline_items
            .iter()
            .filter(|i| matches!(i, InlineItem::Gap { .. }))
            .count()
            + tab.expanded_gaps.len();
        let expand_enabled = !self.state.busy && collapsible_gaps > 0;
        let expand_label = if all_expanded {
            "Collapse all"
        } else {
            "Expand all"
        };
        let entity = cx.entity();
        let entity_for_gap = entity.clone();
        let tab_path = tab.path.clone();
        let expand_path = tab_path.clone();

        // Diff-toolbar tab actions (master toolbar): stage/unstage/
        // discard act now; save stays disabled until the Milestone 4
        // inline editor makes tabs dirty-able.
        let icon_btn = |id: &'static str, label: &'static str, bg: gpui::Rgba, fg: gpui::Rgba| {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .w(px(theme::ICON_BUTTON_SIZE))
                .h(px(theme::ICON_BUTTON_SIZE))
                .rounded(px(theme::RADIUS_ICON_BUTTON))
                .bg(bg)
                .border_1()
                .border_color(theme::border_color())
                .text_color(fg)
                .text_size(px(theme::TEXT_SIZE_TITLE))
                .child(label)
        };
        let stage_tip = if dirty {
            "Save changes before staging"
        } else {
            "Stage"
        };
        let stage_path = tab_path.clone();
        let stage_btn = with_button_tooltip(
            finish_button(
                icon_btn(
                    "stage-tab",
                    "+",
                    theme::soft_button_color(false, false, busy),
                    if busy {
                        theme::text_muted()
                    } else {
                        theme::text_primary()
                    },
                ),
                busy,
                theme::soft_button_color(true, false, busy),
                theme::soft_button_color(false, true, busy),
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.stage_tab(&stage_path, cx);
                }),
            ),
            stage_tip,
        )
        .into_any_element();
        let unstage_path = tab_path.clone();
        let unstage_btn = with_button_tooltip(
            finish_button(
                icon_btn(
                    "unstage-tab",
                    "\u{2212}",
                    theme::soft_button_color(false, false, busy),
                    if busy {
                        theme::text_muted()
                    } else {
                        theme::text_primary()
                    },
                ),
                busy,
                theme::soft_button_color(true, false, busy),
                theme::soft_button_color(false, true, busy),
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.unstage_tab(&unstage_path, cx);
                }),
            ),
            "Unstage",
        )
        .into_any_element();
        let discard_path = tab_path.clone();
        let discard_btn = with_button_tooltip(
            finish_button(
                div()
                    .id("discard-tab")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(theme::ICON_BUTTON_SIZE))
                    .h(px(theme::ICON_BUTTON_SIZE))
                    .rounded(px(theme::RADIUS_ICON_BUTTON))
                    .bg(theme::danger_button_color(false, false, busy))
                    .border_1()
                    .border_color(theme::danger_button_border())
                    .text_color(theme::danger_button_text(false, false, busy))
                    .text_size(px(theme::TEXT_SIZE_TITLE))
                    .child("\u{d7}"),
                busy,
                theme::danger_button_color(true, false, busy),
                theme::danger_button_color(false, true, busy),
                entity_handler(entity.clone(), move |view, _ev, w, cx| {
                    view.discard_tab(&discard_path, w, cx);
                }),
            ),
            "Discard changes",
        )
        .into_any_element();
        let save_enabled = tab.can_edit_inline() && dirty && !busy;
        let save_tip = if !tab.can_edit_inline() {
            "Saving unavailable for this file"
        } else if dirty {
            "Save"
        } else {
            "No unsaved edits"
        };
        let save_path = tab_path.clone();
        let save_btn = with_button_tooltip(
            finish_button(
                icon_btn(
                    "save-tab",
                    "\u{2193}",
                    if save_enabled {
                        theme::accent()
                    } else {
                        theme::disabled_surface()
                    },
                    if save_enabled {
                        theme::text_on_light_accent()
                    } else {
                        theme::text_muted()
                    },
                ),
                !save_enabled,
                theme::accent_hover(),
                theme::accent_pressed(),
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.save_tab(&save_path, cx);
                }),
            ),
            save_tip,
        )
        .into_any_element();

        let loaded_both = tab.diff_loaded && tab.content_loaded;
        let can_edit = tab.can_edit_inline();
        let use_inline = loaded_both
            && tab.content_error.is_none()
            && !(tab.diff_lines.is_empty() && tab.base_lines.is_empty() && !can_edit);
        let make_gap = |gap_index: usize| {
            let gap_path = tab_path.clone();
            entity_handler(entity_for_gap.clone(), move |view, _ev, _w, cx| {
                view.toggle_diff_gap(&gap_path, gap_index, cx);
            })
        };
        let rows: Vec<AnyElement> = if use_inline {
            let mut inline_rows: Vec<AnyElement> = Vec::new();
            for item in inline_items {
                match item {
                    InlineItem::Hunk { anchor, pos } => {
                        if let Some(line) = tab.hunks_before.get(&anchor).and_then(|v| v.get(pos)) {
                            inline_rows.push(hunk_anchor_row(line));
                        }
                    }
                    InlineItem::Removed { anchor, pos } => {
                        if let Some(line) = tab.removed_before.get(&anchor).and_then(|v| v.get(pos))
                        {
                            inline_rows.push(removed_anchor_row(&entity, tab, line));
                        }
                    }
                    InlineItem::File { base_idx } => {
                        inline_rows.push(self.render_file_row(&entity, tab, base_idx));
                    }
                    InlineItem::Extra { anchor, id } => {
                        inline_rows.push(self.render_extra_row(tab, anchor, id));
                    }
                    InlineItem::Gap { gap_index, hidden } => {
                        let (os, oe, ns, ne) = inline_gap_range(tab, &hidden);
                        inline_rows.push(gap_row_element(
                            gap_index,
                            hidden.len(),
                            os,
                            oe,
                            ns,
                            ne,
                            make_gap(gap_index),
                        ));
                    }
                }
            }
            inline_rows
        } else {
            diff_row_elements(&tab.diff_lines, &tab.expanded_gaps, make_gap)
        };

        // Extra toolbar controls: diff-mode segmented control, partial
        // staging action, and conflict resolution actions.
        let is_conflicted = entry.is_some_and(|f| f.conflicted);
        let selected_count = tab.selected_lines.len();
        let mut extra_controls: Vec<AnyElement> = Vec::new();
        for (mode, id, label) in [
            (
                crate::git::DiffMode::Combined,
                "diff-mode-combined",
                "Combined",
            ),
            (crate::git::DiffMode::Staged, "diff-mode-staged", "Staged"),
            (
                crate::git::DiffMode::Unstaged,
                "diff-mode-unstaged",
                "Unstaged",
            ),
        ] {
            let active = tab.diff_mode == mode;
            let mode_path = tab_path.clone();
            extra_controls.push(
                finish_button(
                    div()
                        .id(id)
                        .px_2()
                        .py_1()
                        .rounded(px(theme::RADIUS_ICON_BUTTON))
                        .bg(if active {
                            theme::accent()
                        } else {
                            theme::soft_button_color(false, false, busy)
                        })
                        .border_1()
                        .border_color(theme::border_color())
                        .text_color(if active {
                            theme::text_on_light_accent()
                        } else {
                            theme::text_primary()
                        })
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .child(label),
                    busy,
                    theme::accent_hover(),
                    theme::accent_pressed(),
                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                        view.set_diff_mode(&mode_path, mode, cx);
                    }),
                )
                .into_any_element(),
            );
        }
        if tab.diff_mode != crate::git::DiffMode::Staged && selected_count > 0 {
            let partial_path = tab_path.clone();
            let partial_enabled = !busy && !dirty;
            extra_controls.push(
                finish_button(
                    div()
                        .id("stage-selected-lines")
                        .px_2()
                        .py_1()
                        .rounded(px(theme::RADIUS_ICON_BUTTON))
                        .bg(theme::accent())
                        .border_1()
                        .border_color(theme::border_color())
                        .text_color(if partial_enabled {
                            theme::text_on_light_accent()
                        } else {
                            theme::text_muted()
                        })
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .child(format!("Stage {selected_count} selected line(s)")),
                    !partial_enabled,
                    theme::accent_hover(),
                    theme::accent_pressed(),
                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                        view.stage_selected_pressed(&partial_path, cx);
                    }),
                )
                .into_any_element(),
            );
        }
        if is_conflicted {
            for (side, id, label) in [
                (
                    crate::git::ConflictSide::Ours,
                    "conflict-take-ours",
                    "Take ours",
                ),
                (
                    crate::git::ConflictSide::Theirs,
                    "conflict-take-theirs",
                    "Take theirs",
                ),
            ] {
                let conflict_path = tab_path.clone();
                extra_controls.push(
                    finish_button(
                        div()
                            .id(id)
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_ICON_BUTTON))
                            .bg(theme::soft_button_color(false, false, busy))
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(if busy {
                                theme::text_muted()
                            } else {
                                theme::text_primary()
                            })
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .child(label),
                        busy,
                        theme::soft_button_color(true, false, busy),
                        theme::soft_button_color(false, true, busy),
                        entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                            view.resolve_conflict_pressed(&conflict_path, side, cx);
                        }),
                    )
                    .into_any_element(),
                );
            }
        }

        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_1()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .text_color(if dirty {
                                theme::status_color(crate::git::FileChangeKind::Modified)
                            } else {
                                theme::text_muted()
                            })
                            .child(if dirty { "●" } else { "○" }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .text_color(theme::text_primary())
                            .child(path_label),
                    )
                    .child(finish_button(
                        div()
                            .id("expand-all-gaps")
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_ICON_BUTTON))
                            .bg(theme::soft_button_color(false, false, !expand_enabled))
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(if expand_enabled {
                                theme::text_primary()
                            } else {
                                theme::text_muted()
                            })
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .child(expand_label.to_string()),
                        !expand_enabled,
                        theme::soft_button_color(true, false, false),
                        theme::soft_button_color(false, true, false),
                        entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                            if all_expanded {
                                view.collapse_all_gaps(&expand_path, cx);
                            } else {
                                view.expand_all_gaps(&expand_path, cx);
                            }
                        }),
                    ))
                    .when(unstaged, |this| this.child(stage_btn))
                    .when(staged, |this| this.child(unstage_btn))
                    .child(discard_btn)
                    .child(save_btn)
                    .children(extra_controls),
            )
            .child({
                let mut status_row = div().flex().flex_row().items_center().gap_1().child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_muted())
                        .child(working_status_text(tab)),
                );
                if dirty && !busy {
                    let revert_path = tab_path.clone();
                    status_row = status_row.child(finish_button(
                        div()
                            .id("revert-edits")
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(theme::soft_button_color(false, false, false))
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(theme::text_primary())
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .child("Revert edits"),
                        false,
                        theme::soft_button_color(true, false, false),
                        theme::soft_button_color(false, true, false),
                        entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                            view.revert_tab_edits(&revert_path, cx);
                        }),
                    ));
                }
                status_row
            });

        if !loaded_both {
            body = body.child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("Loading diff..."),
            );
        } else if let Some(err) = &tab.content_error {
            body = body
                .child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .text_color(theme::text_muted())
                        .child(format!("Cannot edit: {err}")),
                )
                .child(
                    div()
                        .id("working-diff-scroll")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .overflow_scroll()
                        .track_scroll(&self.working_scroll)
                        .children(rows),
                );
        } else if tab.diff_lines.is_empty() && tab.base_lines.is_empty() && !can_edit {
            body = body.child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("No textual diff for this file."),
            );
        } else {
            body = body.child(
                div()
                    .id("working-diff-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .track_scroll(&self.working_scroll)
                    .children(rows),
            );
            if can_edit && !busy {
                let add_path = tab_path.clone();
                body = body.child(finish_button(
                    div()
                        .id("inline-add-line")
                        .px_3()
                        .py_1()
                        .rounded(px(theme::RADIUS_BUTTON))
                        .bg(theme::soft_button_color(false, false, false))
                        .border_1()
                        .border_color(theme::border_color())
                        .text_color(theme::text_primary())
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .child("+ Add line"),
                    false,
                    theme::soft_button_color(true, false, false),
                    theme::soft_button_color(false, true, false),
                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                        view.add_line_pressed(&add_path, cx);
                    }),
                ));
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .p(px(theme::SPACE_CARD))
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface_raised())
            .border_1()
            .border_color(theme::border_color())
            .child(body)
            .into_any_element()
    }

    fn render_commit_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(selected) = self.state.active_history() else {
            return self.render_working_body(cx);
        };
        let summary = &selected.details.summary;
        let entity = cx.entity();

        let mut rows: Vec<AnyElement> = Vec::new();
        rows.push(
            finish_button(
                div()
                    .id("back-to-changes")
                    .px_3()
                    .py_1()
                    .rounded(px(theme::RADIUS_BUTTON))
                    .bg(theme::soft_button_color(false, false, false))
                    .border_1()
                    .border_color(theme::border_color())
                    .text_color(theme::text_primary())
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .child("← Back to changes"),
                false,
                theme::soft_button_color(true, false, false),
                theme::soft_button_color(false, true, false),
                cx.listener(Self::on_back_to_working_copy_clicked),
            )
            .into_any_element(),
        );
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .px_1()
                        .rounded(px(theme::RADIUS_BADGE))
                        .bg(theme::accent_badge_tint())
                        .border_1()
                        .border_color(theme::accent())
                        .text_color(theme::accent_badge_text())
                        .text_size(px(theme::TEXT_SIZE_BADGE))
                        .child(summary.short_id.clone()),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_HEADING))
                        .text_color(theme::text_primary())
                        .child(summary.title.clone()),
                )
                .into_any_element(),
        );
        rows.push(
            div()
                .text_size(px(theme::TEXT_SIZE_BADGE))
                .text_color(theme::text_muted())
                .child(format!("{} • {}", summary.author, summary.id))
                .into_any_element(),
        );
        if !summary.body.is_empty() {
            rows.push(
                div()
                    .p_3()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_primary())
                    .child(summary.body.clone())
                    .into_any_element(),
            );
        }
        rows.push(
            div()
                .text_size(px(theme::TEXT_SIZE_TITLE))
                .text_color(theme::text_primary())
                .child(format!("Changed files ({})", selected.details.files.len()))
                .into_any_element(),
        );
        if selected.details.files.is_empty() {
            rows.push(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("No files changed in this commit.")
                    .into_any_element(),
            );
        } else {
            for file in selected.details.files.iter() {
                let kind = file.kind;
                let is_open = selected.open_file.as_ref() == Some(&file.path);
                let path = file.path.clone();
                let old_path = file.old_path.clone();
                rows.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded(px(theme::RADIUS_ROW))
                        .bg(theme::row_background())
                        .border_1()
                        .border_color(theme::row_border())
                        .child(
                            div()
                                .px_1()
                                .rounded(px(theme::RADIUS_BADGE))
                                .bg(theme::status_tint(kind))
                                .border_1()
                                .border_color(theme::status_color(kind))
                                .text_color(theme::status_color(kind))
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .child(format!(" {} ", kind.code())),
                        )
                        .child(
                            div()
                                .id(format!("history-file-{}", path.display()))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .px_1()
                                .py_1()
                                .rounded(px(theme::RADIUS_BUTTON))
                                .bg(if is_open {
                                    theme::tab_active_color()
                                } else {
                                    theme::soft_button_color(false, false, false)
                                })
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .text_color(theme::text_primary())
                                .cursor_pointer()
                                .on_click(entity_handler(
                                    entity.clone(),
                                    move |view, _ev, _w, cx| {
                                        view.history_file_clicked(
                                            path.clone(),
                                            old_path.clone(),
                                            cx,
                                        );
                                    },
                                ))
                                .child(historic_path_label(file)),
                        )
                        .into_any_element(),
                );
            }
        }

        if let Some(open_path) = selected.open_file.clone() {
            let old_path = selected
                .details
                .files
                .iter()
                .find(|file| file.path == open_path)
                .and_then(|file| file.old_path.clone());
            let label_file = HistoricFile {
                path: open_path.clone(),
                old_path: old_path.clone(),
                kind: crate::git::FileChangeKind::Modified,
            };
            rows.push(
                div()
                    .text_size(px(theme::TEXT_SIZE_TITLE))
                    .text_color(theme::text_primary())
                    .child(format!("Diff — {}", historic_path_label(&label_file)))
                    .into_any_element(),
            );
            if selected.loading_diff_path.as_deref() == Some(open_path.as_path()) {
                rows.push(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .text_color(theme::text_muted())
                        .child("Loading diff...")
                        .into_any_element(),
                );
            } else {
                match selected.file_diffs.get(&open_path) {
                    Some(lines) if !lines.is_empty() => {
                        let empty_gaps = HashSet::new();
                        let expanded = selected
                            .expanded_gaps
                            .get(&open_path)
                            .unwrap_or(&empty_gaps);
                        let path_for_gap = open_path.clone();
                        let entity_for_gap = entity.clone();
                        let diff_rows = diff_row_elements(lines, expanded, |gap_index| {
                            let path_owned = path_for_gap.clone();
                            entity_handler(entity_for_gap.clone(), move |view, _ev, _w, cx| {
                                view.toggle_history_gap(path_owned.clone(), gap_index, cx);
                            })
                        });
                        rows.extend(diff_rows);
                    }
                    _ => rows.push(
                        div()
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .text_color(theme::text_muted())
                            .child("No textual diff for this file.")
                            .into_any_element(),
                    ),
                }
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .p(px(theme::SPACE_CARD))
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface_raised())
            .border_1()
            .border_color(theme::border_color())
            .child(
                div()
                    .id("commit-detail-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .overflow_scroll()
                    .track_scroll(&self.detail_scroll)
                    .children(rows),
            )
            .into_any_element()
    }

    fn on_back_to_working_copy_clicked(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.back_to_working_copy(cx);
    }

    // -- Overlays ---------------------------------------------------------------
    //
    // Master layer order (stack): content, working, toast, context
    // menu, stash editor, stash list. The working indicator stays in
    // the header (Milestone 1); the rest render here as absolute
    // layers inside the relative root.

    /// Changes statistics card as a separate overlay layer, anchored
    /// at the cursor position where the `i` button hover (or click)
    /// opened it and clamped to the window. Unlike the inline card it
    /// replaced, it never shifts the layout.
    fn render_changes_stats_overlay(
        &self,
        cx: &mut Context<Self>,
        window_size: Size<Pixels>,
    ) -> AnyElement {
        if !self.state.changes_stats_visible {
            return div().into_any_element();
        }
        let Some(anchor) = self.state.changes_stats_anchor else {
            return div().into_any_element();
        };
        let (offset_x, offset_y) = stats_offset(anchor, window_size);
        div()
            .absolute()
            .left(px(offset_x))
            .top(px(offset_y))
            .child(self.render_stats_card(cx))
            .into_any_element()
    }

    fn render_context_menu_overlay(
        &self,
        cx: &mut Context<Self>,
        window_size: Size<Pixels>,
    ) -> AnyElement {
        let Some(menu) = self.state.history_context_menu.clone() else {
            return div().into_any_element();
        };
        let oid = menu.oid.clone();
        let summary = self.state.history.iter().find(|c| c.id == oid);
        let short = summary.map_or("????????".to_string(), |c| c.short_id.clone());
        let title: String = summary
            .map_or("Unknown commit".to_string(), |c| c.title.clone())
            .chars()
            .take(40)
            .collect();
        let meta = summary.map_or(String::new(), |c| c.author.clone());
        let busy = self.state.busy;
        let entity = cx.entity();

        let divider = || div().h(px(1.)).w_full().bg(theme::menu_divider());

        let copy_oid = oid.clone();
        let checkout_oid = oid.clone();
        let revert_oid = oid.clone();
        let branch_oid = oid.clone();
        let reset_oid = oid.clone();
        let card = div()
            .flex()
            .flex_col()
            .gap_1()
            .w(px(300.))
            .p(px(10.))
            .rounded(px(theme::RADIUS_MENU))
            .bg(theme::context_menu_surface())
            .border_1()
            .border_color(theme::border_color())
            .on_mouse_move(entity_handler(entity.clone(), |view, _ev, _w, cx| {
                view.menu_hover_entered(cx);
            }))
            .on_mouse_exit(entity_handler(entity.clone(), |view, _ev, _w, cx| {
                view.menu_hover_exited(cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_SECTION))
                            .text_color(theme::text_muted())
                            .child("COMMIT ACTIONS"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .px_1()
                                    .rounded(px(theme::RADIUS_BADGE))
                                    .bg(theme::accent_badge_tint())
                                    .border_1()
                                    .border_color(theme::accent())
                                    .text_color(theme::accent_badge_text())
                                    .text_size(px(theme::TEXT_SIZE_BADGE))
                                    .child(short),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(theme::TEXT_SIZE_BODY))
                                            .text_color(theme::text_primary())
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_SIZE_BADGE))
                                            .text_color(theme::text_muted())
                                            .child(meta),
                                    ),
                            ),
                    ),
            )
            .child(divider())
            .child(menu_button(
                "history-copy-id",
                "Copy commit ID".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.history_copy_id(copy_oid.clone(), cx);
                }),
            ))
            .child(menu_button(
                "history-checkout",
                "Check out this commit".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.checkout_requested(checkout_oid.clone(), cx);
                }),
            ))
            .child(menu_button(
                "history-revert",
                "Revert this commit".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.revert_requested(revert_oid.clone(), cx);
                }),
            ))
            .child(divider())
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_SECTION))
                    .text_color(theme::text_muted())
                    .child("CREATE BRANCH"),
            )
            .child(self.branch_name_input.clone())
            .child(menu_button(
                "history-branch",
                "Create branch here".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.branch_requested(branch_oid.clone(), cx);
                }),
            ))
            .child(divider())
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_SECTION))
                    .text_color(theme::text_muted())
                    .child("DANGER ZONE"),
            )
            .child(menu_button(
                "history-reset",
                "Reset current branch here (--hard)".to_string(),
                busy,
                true,
                entity_handler(entity.clone(), move |view, _ev, w, cx| {
                    view.reset_requested(reset_oid.clone(), w, cx);
                }),
            ));

        let (offset_x, offset_y) = menu_offset(menu.position, window_size);
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .child(overlay_backdrop(entity.clone(), |view, cx| {
                view.menu_backdrop_pressed(cx);
            }))
            .child(
                div()
                    .absolute()
                    .left(px(offset_x))
                    .top(px(offset_y))
                    .child(div().occlude().child(card)),
            )
            .into_any_element()
    }

    /// Repository sidebar right-click menu as a floating popup anchored
    /// at the cursor: live avatar preview, custom initials, palette
    /// color swatches, path edit (typed or browsed), and removal from
    /// the repositories list. Clicking outside (the backdrop) or
    /// pressing Escape closes it.
    fn render_repository_menu_overlay(
        &self,
        cx: &mut Context<Self>,
        window_size: Size<Pixels>,
    ) -> AnyElement {
        let Some(menu) = self.state.repo_context_menu.clone() else {
            return div().into_any_element();
        };
        let repo = menu.repo.clone();
        let exists = repo.exists();
        let busy = self.state.busy;
        let entity = cx.entity();
        let appearance = self.repository_appearance(&repo);
        let override_color = appearance.and_then(|pref| pref.color_index);
        let auto_initials = crate::app::state::repository_initials(&repo);
        let draft_initials = self.repo_initials_input.read(cx).state().text().to_string();
        let preview_initials = if let Ok(Some(initials)) =
            crate::app::state::validate_repository_initials(&draft_initials)
        {
            initials
        } else {
            appearance
                .and_then(|pref| pref.initials.clone())
                .unwrap_or_else(|| auto_initials.clone())
        };
        let (preview_bg, preview_fg) = if exists {
            theme::repo_avatar_colors_with_override(&repo, override_color)
        } else {
            (theme::disabled_surface(), theme::text_muted())
        };

        let divider = || div().h(px(1.)).w_full().bg(theme::menu_divider());
        let section_label = |text: &'static str| {
            div()
                .text_size(px(theme::TEXT_SIZE_SECTION))
                .text_color(theme::text_muted())
                .child(text)
                .into_any_element()
        };

        let mut swatches = div().flex().flex_row().gap_1().items_center();
        for index in 0..theme::REPO_AVATAR_COLOR_COUNT {
            let (swatch_bg, _) = theme::repo_avatar_color_at(index);
            let selected = override_color == Some(index);
            swatches = swatches.child(finish_button(
                div()
                    .id(("repo-color-swatch", index))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(28.))
                    .h(px(28.))
                    .rounded(px(theme::RADIUS_BUTTON))
                    .bg(swatch_bg)
                    .border_1()
                    .border_color(if selected {
                        theme::accent()
                    } else {
                        theme::border_color()
                    })
                    .text_color(theme::background())
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .child(if selected { "✓" } else { "" }),
                busy,
                theme::repo_avatar_hover_color(swatch_bg),
                theme::repo_avatar_pressed_color(swatch_bg),
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.set_repository_color(Some(index), cx);
                }),
            ));
        }
        swatches = swatches.child(finish_button(
            div()
                .id("repo-color-auto")
                .flex()
                .items_center()
                .justify_center()
                .h(px(28.))
                .px_2()
                .rounded(px(theme::RADIUS_BUTTON))
                .bg(theme::soft_button_color(false, false, busy))
                .border_1()
                .border_color(theme::border_color())
                .text_color(if override_color.is_some() && !busy {
                    theme::text_primary()
                } else {
                    theme::text_muted()
                })
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child("Auto"),
            busy || override_color.is_none(),
            theme::soft_button_color(true, false, busy),
            theme::soft_button_color(false, true, busy),
            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                view.set_repository_color(None, cx);
            }),
        ));

        let remove_target = repo.clone();
        let card = div()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(theme::REPO_CONTEXT_MENU_WIDTH))
            .p_3()
            .rounded(px(theme::RADIUS_MENU))
            .bg(theme::context_menu_surface())
            .border_1()
            .border_color(theme::border_color())
            .shadow_md()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(theme::REPO_AVATAR_SIZE))
                            .h(px(theme::REPO_AVATAR_SIZE))
                            .rounded(px(theme::RADIUS_AVATAR))
                            .bg(preview_bg)
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(preview_fg)
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .child(preview_initials),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(theme::TEXT_SIZE_BODY))
                                    .text_color(theme::text_primary())
                                    .child(repo_folder_name(&repo)),
                            )
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                                    .text_color(theme::text_muted())
                                    .child(repo.display().to_string()),
                            ),
                    ),
            )
            .child(divider())
            .child(section_label("ICON INITIALS"))
            .child(self.repo_initials_input.clone())
            .child(menu_button(
                "repo-initials-apply",
                "Apply initials".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.apply_repository_initials(cx);
                }),
            ))
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child(format!(
                        "1-3 letters, or leave empty for the automatic \"{auto_initials}\"."
                    )),
            )
            .child(section_label("ICON COLOR"))
            .child(swatches)
            .child(divider())
            .child(section_label("PATH"))
            .child(self.repo_path_input.clone())
            .child(menu_button(
                "repo-path-apply",
                "Apply path".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), move |view, _ev, window, cx| {
                    view.apply_repository_path_pressed(window, cx);
                }),
            ))
            .child(menu_button(
                "repo-path-browse",
                "Browse...".to_string(),
                busy,
                false,
                entity_handler(entity.clone(), move |view, _ev, window, cx| {
                    view.browse_repository_path_pressed(window, cx);
                }),
            ))
            .child(divider())
            .child(menu_button(
                "repo-remove-from-list",
                "Remove from repositories list".to_string(),
                busy,
                true,
                entity_handler(entity.clone(), move |view, _ev, window, cx| {
                    view.state.close_repository_menu();
                    view.remove_repository_requested(remove_target.clone(), window, cx);
                }),
            ));

        let (offset_x, offset_y) = clamped_card_offset(
            menu.position,
            window_size,
            theme::REPO_CONTEXT_MENU_WIDTH,
            theme::REPO_CONTEXT_MENU_HEIGHT,
        );
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .child(overlay_backdrop(entity.clone(), |view, cx| {
                view.close_repository_menu_pressed(cx);
            }))
            .child(
                div()
                    .absolute()
                    .left(px(offset_x))
                    .top(px(offset_y))
                    .child(div().occlude().child(card)),
            )
            .into_any_element()
    }

    fn render_stash_editor_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.stash_editor_open {
            return div().into_any_element();
        }
        let busy = self.state.busy;
        let entity = cx.entity();
        let untracked_label = if self.state.stash_include_untracked {
            "☑ Include untracked files"
        } else {
            "☐ Include untracked files"
        };
        let card = div()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(360.))
            .p_3()
            .rounded(px(theme::RADIUS_MENU))
            .bg(theme::context_menu_surface())
            .border_1()
            .border_color(theme::border_color())
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_SECTION))
                    .text_color(theme::text_muted())
                    .child("STASH CHANGES"),
            )
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_primary())
                    .child("Temporarily save your changes."),
            )
            .child(self.stash_message_input.clone())
            .child(menu_button(
                "stash-untracked-toggle",
                untracked_label.to_string(),
                busy,
                false,
                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                    view.toggle_untracked_pressed(cx);
                }),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .w_full()
                    .child(finish_button(
                        div()
                            .id("stash-cancel")
                            .flex_1()
                            .text_center()
                            .px_3()
                            .py_1()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(theme::soft_button_color(false, false, false))
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(theme::text_primary())
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .child("Cancel"),
                        false,
                        theme::soft_button_color(true, false, false),
                        theme::soft_button_color(false, true, false),
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.close_stash_editor_pressed(cx);
                        }),
                    ))
                    .child(finish_button(
                        div()
                            .id("stash-confirm")
                            .flex_1()
                            .text_center()
                            .px_3()
                            .py_1()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(theme::primary_button_color(false, false, busy))
                            .text_color(if busy {
                                theme::text_muted()
                            } else {
                                theme::text_on_light_accent()
                            })
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .child("Stash changes"),
                        busy,
                        theme::primary_button_color(true, false, busy),
                        theme::primary_button_color(false, true, busy),
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.stash_confirmed_pressed(cx);
                        }),
                    )),
            );
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .child(overlay_backdrop(entity.clone(), |view, cx| {
                view.close_stash_editor_pressed(cx);
            }))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().occlude().child(card)),
            )
            .into_any_element()
    }

    fn render_stash_list_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.stash_list_open {
            return div().into_any_element();
        }
        let busy = self.state.busy;
        let entity = cx.entity();
        let divider = || div().h(px(1.)).w_full().bg(theme::menu_divider());

        let mut entries: Vec<AnyElement> = Vec::new();
        for entry in self.state.stash_list.iter() {
            let index = entry.index;
            entries.push(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .p_2()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .px_1()
                                    .rounded(px(theme::RADIUS_BADGE))
                                    .bg(theme::accent_badge_tint())
                                    .border_1()
                                    .border_color(theme::accent())
                                    .text_color(theme::accent_badge_text())
                                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                                    .child(format!("#{}", entry.index)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(theme::TEXT_SIZE_BODY))
                                    .text_color(theme::text_primary())
                                    .child(entry.message.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .child(finish_button(
                                div()
                                    .id(("stash-pop", index))
                                    .px_3()
                                    .py_1()
                                    .rounded(px(theme::RADIUS_BUTTON))
                                    .bg(theme::soft_button_color(false, false, busy))
                                    .border_1()
                                    .border_color(theme::border_color())
                                    .text_color(if busy {
                                        theme::text_muted()
                                    } else {
                                        theme::text_primary()
                                    })
                                    .text_size(px(theme::TEXT_SIZE_BODY))
                                    .child("Pop"),
                                busy,
                                theme::soft_button_color(true, false, busy),
                                theme::soft_button_color(false, true, busy),
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.pop_stash_requested(index, cx);
                                }),
                            ))
                            .child(finish_button(
                                div()
                                    .id(("stash-drop", index))
                                    .px_3()
                                    .py_1()
                                    .rounded(px(theme::RADIUS_BUTTON))
                                    .bg(theme::danger_button_color(false, false, busy))
                                    .border_1()
                                    .border_color(theme::danger_button_border())
                                    .text_color(theme::danger_button_text(false, false, busy))
                                    .text_size(px(theme::TEXT_SIZE_BODY))
                                    .child("Drop"),
                                busy,
                                theme::danger_button_color(true, false, busy),
                                theme::danger_button_color(false, true, busy),
                                entity_handler(entity.clone(), move |view, _ev, w, cx| {
                                    view.drop_stash_requested(index, w, cx);
                                }),
                            )),
                    )
                    .into_any_element(),
            );
        }
        if !self.state.stash_list_loading && self.state.stash_list.is_empty() {
            entries.push(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("No saved stashes yet.")
                    .into_any_element(),
            );
        }

        let show_hint = self.state.stash_list_loading || !self.state.stash_list.is_empty();
        let mut card_children: Vec<AnyElement> = vec![
            div()
                .text_size(px(theme::TEXT_SIZE_SECTION))
                .text_color(theme::text_muted())
                .child("STASH LIST")
                .into_any_element(),
        ];
        if show_hint {
            card_children.push(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("Pop restores a stash. Drop deletes it permanently.")
                    .into_any_element(),
            );
        }
        card_children.push(divider().into_any_element());
        card_children.push(
            div()
                .id("stash-list-scroll")
                .flex()
                .flex_col()
                .gap_1()
                .h(px(280.))
                .w_full()
                .overflow_scroll()
                .children(entries)
                .into_any_element(),
        );
        card_children.push(divider().into_any_element());
        card_children.push(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .w_full()
                .child(finish_button(
                    div()
                        .id("stash-list-refresh")
                        .flex_1()
                        .text_center()
                        .px_3()
                        .py_1()
                        .rounded(px(theme::RADIUS_BUTTON))
                        .bg(theme::soft_button_color(false, false, busy))
                        .border_1()
                        .border_color(theme::border_color())
                        .text_color(if busy {
                            theme::text_muted()
                        } else {
                            theme::text_primary()
                        })
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .child("Refresh"),
                    busy,
                    theme::soft_button_color(true, false, busy),
                    theme::soft_button_color(false, true, busy),
                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                        view.open_stash_list_pressed(cx);
                    }),
                ))
                .child(finish_button(
                    div()
                        .id("stash-list-close")
                        .flex_1()
                        .text_center()
                        .px_3()
                        .py_1()
                        .rounded(px(theme::RADIUS_BUTTON))
                        .bg(theme::soft_button_color(false, false, false))
                        .border_1()
                        .border_color(theme::border_color())
                        .text_color(theme::text_primary())
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .child("Close"),
                    false,
                    theme::soft_button_color(true, false, false),
                    theme::soft_button_color(false, true, false),
                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                        view.close_stash_list_pressed(cx);
                    }),
                ))
                .into_any_element(),
        );

        let card = div()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(420.))
            .p_3()
            .rounded(px(theme::RADIUS_MENU))
            .bg(theme::context_menu_surface())
            .border_1()
            .border_color(theme::border_color())
            .children(card_children);
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .child(overlay_backdrop(entity.clone(), |view, cx| {
                view.close_stash_list_pressed(cx);
            }))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().occlude().child(card)),
            )
            .into_any_element()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The editor entities own editing state; mirror their text into
        // the model so can_commit and later commit flows read one source.
        let title_text = self.title_input.read(cx).state().text().to_string();
        if self.state.commit_title != title_text {
            self.state.commit_title = title_text;
        }
        let body_text = self.body_input.read(cx).state().text().to_string();
        if self.state.commit_body != body_text {
            self.state.commit_body = body_text;
        }
        let stash_text = self.stash_message_input.read(cx).state().text().to_string();
        if self.state.stash_message != stash_text {
            self.state.set_stash_message(stash_text);
        }
        let branch_text = self.branch_name_input.read(cx).state().text().to_string();
        if self.state.new_branch_name != branch_text {
            self.state.new_branch_name = branch_text;
        }
        if let Some(entity) = self.pending_focus.take() {
            window.focus(&entity.focus_handle(cx), cx);
        }
        let working = self.state.working_visible;
        let spinner = spinner_glyph(self.state.spinner_frame);
        let window_size = window.bounds().size;
        let entity = cx.entity();

        // Floating toast near the bottom edge. Destructive actions confirm
        // via modal GPUI prompts, so the toast only carries Dismiss.
        let toast_element = match self.state.toast.clone() {
            Some(toast) => {
                let (background, border) = theme::toast_colors(toast.kind);
                let actions = div().flex().flex_row().gap_1().child(finish_button(
                    div()
                        .id("dismiss-toast")
                        .px_2()
                        .py_1()
                        .rounded(px(theme::RADIUS_ICON_BUTTON))
                        .bg(theme::soft_button_color(false, false, false))
                        .border_1()
                        .border_color(theme::border_color())
                        .text_color(theme::text_primary())
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .child("Dismiss"),
                    false,
                    theme::soft_button_color(true, false, false),
                    theme::soft_button_color(false, true, false),
                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                        view.dismiss_toast_pressed(cx);
                    }),
                ));
                div()
                    .absolute()
                    .bottom(px(28.))
                    .left_0()
                    .right_0()
                    .flex()
                    .flex_row()
                    .justify_center()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px_4()
                            .py_2()
                            .rounded(px(theme::RADIUS_TOAST))
                            .bg(background)
                            .border_1()
                            .border_color(border)
                            .text_color(theme::text_on_accent())
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .child(div().flex_1().child(toast.text))
                            .child(actions),
                    )
                    .into_any_element()
            }
            None => div().into_any_element(),
        };

        let right_body = if self.state.active_history().is_some() {
            self.render_commit_detail(cx)
        } else {
            self.render_working_body(cx)
        };

        // Only reserve the tab-bar strip (and the gap after it) when a
        // tab exists; an empty bar left a phantom gap above the body
        // whenever no diff was open.
        let mut right_pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .p_2()
            .gap_2();
        if !self.state.tabs.is_empty() || !self.state.history_tabs.is_empty() {
            right_pane = right_pane.child(self.render_tab_bar(cx));
        }
        let right_pane = right_pane.child(right_body);

        div()
            .id("app-root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .key_context("AppRoot")
            .track_focus(&self.root_focus)
            .on_action(cx.listener(Self::on_quit_pressed))
            .on_action(cx.listener(Self::on_escape_pressed))
            .on_click(cx.listener(Self::root_click_pressed))
            .bg(theme::background())
            .text_color(theme::text_primary())
            .text_size(px(theme::TEXT_SIZE_BODY))
            // Header: repository bar.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .border_b_1()
                    .border_color(theme::border_color())
                    .bg(theme::surface_raised())
                    .child(img("icons/fgcommit.svg").size(px(theme::HEADER_ICON_SIZE)))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_LOGO))
                            .text_color(theme::accent())
                            .child("FGCommit"),
                    )
                    .child(
                        div()
                            .text_color(theme::text_muted())
                            .child(format!("Repo: {}", repo_folder_name(&self.state.repo_path))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .text_color(theme::accent())
                            .child(if working {
                                format!("{spinner} Working...")
                            } else {
                                String::new()
                            }),
                    )
                    .child(finish_button(
                        open_button(),
                        false,
                        theme::accent_hover(),
                        theme::accent_pressed(),
                        cx.listener(Self::on_open_clicked),
                    ))
                    .child(with_button_tooltip(
                        finish_button(
                            crate::app::remote_panel::remote_toggle_button(
                                self.state.remote_open(),
                            ),
                            false,
                            if self.state.remote_open() {
                                theme::accent_hover()
                            } else {
                                theme::soft_button_color(true, false, false)
                            },
                            if self.state.remote_open() {
                                theme::accent_pressed()
                            } else {
                                theme::soft_button_color(false, true, false)
                            },
                            cx.listener(Self::on_toggle_remote_sidebar_clicked),
                        ),
                        "Remote",
                    ))
                    .child(with_button_tooltip(
                        finish_button(
                            repo_sidebar_toggle_button(self.state.repo_sidebar_open()),
                            false,
                            if self.state.repo_sidebar_open() {
                                theme::accent_hover()
                            } else {
                                theme::soft_button_color(true, false, false)
                            },
                            if self.state.repo_sidebar_open() {
                                theme::accent_pressed()
                            } else {
                                theme::soft_button_color(false, true, false)
                            },
                            cx.listener(Self::on_toggle_repo_sidebar_clicked),
                        ),
                        "Repositories",
                    )),
            )
            .child(self.render_repo_banner(cx))
            // Body: left pane, diff pane, and the repositories rail on
            // the right edge. The whole left column scrolls as one page.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w(px(theme::PANE_WIDTH))
                            .h_full()
                            .min_h_0()
                            .border_r_1()
                            .border_color(theme::border_color())
                            .bg(theme::surface())
                            .child(
                                div()
                                    .id("left-page")
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h_0()
                                    .gap_2()
                                    .p_2()
                                    .overflow_scroll()
                                    .track_scroll(&self.left_scroll)
                                    .child(self.render_commit_panel(cx))
                                    .child(self.render_changes(cx))
                                    .child(self.render_history_panel(cx)),
                            ),
                    )
                    .child(right_pane)
                    .child(self.render_repository_sidebar(cx))
                    .child(self.render_remote_panel(cx)),
            )
            .child(toast_element)
            .child(self.render_changes_stats_overlay(cx, window_size))
            .child(self.render_context_menu_overlay(cx, window_size))
            .child(self.render_stash_editor_overlay(cx))
            .child(self.render_stash_list_overlay(cx))
            .child(self.render_remote_settings_overlay(cx))
            .child(self.render_profile_settings_overlay(cx))
            .child(self.render_repository_menu_overlay(cx, window_size))
    }
}

/// Embedded taskbar/window icon, rasterized from
/// `packaging/common/fgcommit.svg` into `assets/fgcommit.png`.
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../../assets/fgcommit.png");

/// Logo SVG served to `img("icons/fgcommit.svg")` in the header.
const FGCOMMIT_SVG: &[u8] = include_bytes!("../../packaging/common/fgcommit.svg");
/// Folder-open icon SVG served to `svg().path("icons/folder-open.svg")`
/// in the Open repo button.
const FOLDER_OPEN_SVG: &[u8] = include_bytes!("../../assets/icons/folder-open.svg");
/// Panel-right icon SVG served to `svg().path("icons/repo-sidebar.svg")`
/// in the repositories-sidebar toggle button.
const REPO_SIDEBAR_SVG: &[u8] = include_bytes!("../../assets/icons/repo-sidebar.svg");
/// Globe icon SVG served to `svg().path("icons/remote.svg")` in the
/// Remote toggle button.
const REMOTE_SVG: &[u8] = include_bytes!("../../assets/icons/remote.svg");
/// Downward chevron SVG for the Remote dropdown triggers.
const CHEVRON_DOWN_SVG: &[u8] = include_bytes!("../../assets/icons/chevron-down.svg");
/// Settings gear SVG for the Remote panel entries.
const GEAR_SVG: &[u8] = include_bytes!("../../assets/icons/gear.svg");
/// Up arrow SVG for remote reorder buttons.
const ARROW_UP_SVG: &[u8] = include_bytes!("../../assets/icons/arrow-up.svg");
/// Down arrow SVG for remote reorder buttons.
const ARROW_DOWN_SVG: &[u8] = include_bytes!("../../assets/icons/arrow-down.svg");
/// Checkmark SVG marking the selected remote / active profile.
const CHECK_SVG: &[u8] = include_bytes!("../../assets/icons/check.svg");

/// Asset source for the embedded header SVGs.
struct EmbeddedAssets;

impl AssetSource for EmbeddedAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(match path {
            "icons/fgcommit.svg" => Some(Cow::Borrowed(FGCOMMIT_SVG)),
            "icons/folder-open.svg" => Some(Cow::Borrowed(FOLDER_OPEN_SVG)),
            "icons/repo-sidebar.svg" => Some(Cow::Borrowed(REPO_SIDEBAR_SVG)),
            "icons/remote.svg" => Some(Cow::Borrowed(REMOTE_SVG)),
            "icons/chevron-down.svg" => Some(Cow::Borrowed(CHEVRON_DOWN_SVG)),
            "icons/gear.svg" => Some(Cow::Borrowed(GEAR_SVG)),
            "icons/arrow-up.svg" => Some(Cow::Borrowed(ARROW_UP_SVG)),
            "icons/arrow-down.svg" => Some(Cow::Borrowed(ARROW_DOWN_SVG)),
            "icons/check.svg" => Some(Cow::Borrowed(CHECK_SVG)),
            _ => None,
        })
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        let paths = [
            "icons/fgcommit.svg",
            "icons/folder-open.svg",
            "icons/repo-sidebar.svg",
            "icons/remote.svg",
            "icons/chevron-down.svg",
            "icons/gear.svg",
            "icons/arrow-up.svg",
            "icons/arrow-down.svg",
            "icons/check.svg",
        ];
        Ok(paths
            .iter()
            .filter(|candidate| candidate.starts_with(path))
            .map(|candidate| SharedString::from(*candidate))
            .collect())
    }
}

/// Decode the embedded PNG into the window icon (X11; Wayland uses the
/// `fgcommit` app_id + desktop file). `None` (with a warning log) when
/// undecodable, so the app still starts without an icon.
fn window_icon() -> Option<std::sync::Arc<image::RgbaImage>> {
    match image::load_from_memory(WINDOW_ICON_PNG) {
        Ok(img) => Some(std::sync::Arc::new(img.to_rgba8())),
        Err(err) => {
            log::warn!("window icon unavailable: {err}");
            None
        }
    }
}

/// Build and run the GPUI application.
pub fn run() {
    gpui_platform::application()
        .with_assets(EmbeddedAssets)
        .run(|cx: &mut App| {
            crate::widgets::text_field::init(cx);
            crate::widgets::text_area::init(cx);
            // GPUI's static Keystroke::parse rejects the secondary modifier
            // alias (it needs parse_with_os); use platform literals instead:
            // Ctrl elsewhere, Cmd on macOS.
            #[cfg(not(target_os = "macos"))]
            let quit_key = KeyBinding::new("ctrl-q", QuitApp, None);
            #[cfg(target_os = "macos")]
            let quit_key = KeyBinding::new("cmd-q", QuitApp, None);
            cx.bind_keys([
                quit_key,
                KeyBinding::new("escape", CloseOverlays, None),
                KeyBinding::new("escape", PromptCancel, Some("FgPrompt")),
            ]);
            // Render modal confirmations with the dark theme instead of
            // GPUI's default light fallback prompt.
            cx.set_prompt_builder(|_level, message, detail, answers, handle, window, cx| {
                let view = cx.new(|cx| ThemePromptView {
                    message: message.to_string(),
                    detail: detail.map(str::to_string),
                    actions: answers.iter().map(|a| a.label().clone()).collect(),
                    focus: cx.focus_handle(),
                });
                handle.with_view(view, window, cx)
            });
            // QuitApp is handled on the root view (see `on_quit_pressed`) so a
            // background git operation can never be interrupted mid-sequence
            // by an unconditional app-level quit.

            let bounds = Bounds::centered(
                None,
                size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
                cx,
            );
            let opening = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("FGCommit — Git Commit GUI".into()),
                        ..Default::default()
                    }),
                    app_id: Some("fgcommit".to_string()),
                    icon: window_icon(),
                    ..Default::default()
                },
                |_, cx| cx.new(AppView::new),
            );
            cx.spawn(async move |cx| match opening.await {
                Ok(window) => {
                    if let Err(err) = window.update(cx, |view, window, cx| {
                        let focus_handle = view.title_input.focus_handle(cx);
                        window.focus(&focus_handle, cx);
                        cx.activate(true);
                    }) {
                        log::error!("failed to focus commit title field: {err:#}");
                    }
                }
                Err(err) => log::error!("failed to open window: {err:#}"),
            })
            .detach();
        });
}

#[cfg(test)]
mod tests {
    use super::{
        EmbeddedAssets, SPINNER_FRAMES, changes_content_height, history_content_height,
        menu_offset, open_tab_refresh_paths, repo_folder_name, resolve_startup_repository,
        scrollbar_geometry, should_close_menu, spinner_glyph, stats_offset,
    };
    use crate::app::state::{AppState, DiffTab};
    use std::path::{Path, PathBuf};

    fn loaded_tab(repo: &std::path::Path, name: &str) -> DiffTab {
        let mut tab = DiffTab::new(PathBuf::from(name));
        tab.diff_loaded = true;
        tab.content_loaded = true;
        tab.base_lines = vec!["one".to_string()];
        tab.snapshot_disk_state(repo);
        tab
    }

    #[test]
    fn embedded_icon_is_a_png_asset() {
        assert!(super::WINDOW_ICON_PNG.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(!super::WINDOW_ICON_PNG.is_empty());
    }

    #[test]
    fn window_icon_decodes_for_taskbar() {
        assert!(super::window_icon().is_some());
    }

    #[test]
    fn repo_folder_name_shows_only_the_last_component() {
        assert_eq!(
            repo_folder_name(std::path::Path::new("/home/user/projects/fgcommit")),
            "fgcommit"
        );
        assert_eq!(repo_folder_name(std::path::Path::new("/tmp/demo/")), "demo");
        assert_eq!(repo_folder_name(std::path::Path::new("/")), "/");
        assert_eq!(repo_folder_name(std::path::Path::new("repo")), "repo");
    }

    #[test]
    fn changes_content_height_counts_rows_and_gaps() {
        assert_eq!(changes_content_height(0), 0.0);
        assert_eq!(changes_content_height(1), 32.0);
        assert_eq!(
            changes_content_height(crate::theme::CHANGES_VISIBLE_ROWS),
            crate::theme::CHANGES_MAX_HEIGHT
        );
        assert_eq!(changes_content_height(6), 212.0);
    }

    #[test]
    fn history_content_height_counts_rows_and_gaps() {
        assert_eq!(history_content_height(0), 0.0);
        assert_eq!(history_content_height(1), crate::theme::HISTORY_ROW_HEIGHT);
        assert_eq!(
            history_content_height(crate::theme::HISTORY_VISIBLE_ROWS),
            crate::theme::HISTORY_MAX_HEIGHT
        );
        assert!(
            history_content_height(crate::theme::HISTORY_VISIBLE_ROWS + 1)
                > crate::theme::HISTORY_MAX_HEIGHT
        );
    }

    #[test]
    fn header_logo_text_size_matches_header_icon_size() {
        assert_eq!(crate::theme::TEXT_SIZE_LOGO, crate::theme::HEADER_ICON_SIZE);
    }

    #[test]
    fn repository_avatar_color_override_wins_over_path_hash() {
        let path = std::path::Path::new("/home/user/project");
        assert_eq!(crate::theme::REPO_AVATAR_COLOR_COUNT, 8);
        let fallback = crate::theme::repo_avatar_colors_with_override(path, None);
        let automatic = crate::theme::repo_avatar_colors(path);
        assert!(
            fallback.0.r == automatic.0.r
                && fallback.0.g == automatic.0.g
                && fallback.0.b == automatic.0.b
        );
        let overridden = crate::theme::repo_avatar_colors_with_override(path, Some(1));
        let palette_entry = crate::theme::repo_avatar_color_at(1);
        assert!(
            overridden.0.r == palette_entry.0.r
                && overridden.0.g == palette_entry.0.g
                && overridden.0.b == palette_entry.0.b
        );
    }

    #[test]
    fn scrollbar_geometry_tracks_the_scroll_offset() {
        let viewport = crate::theme::CHANGES_MAX_HEIGHT;
        let content = changes_content_height(6);
        let (thumb_height, thumb_top) = scrollbar_geometry(viewport, content, 0.0);
        assert!((thumb_height - viewport * viewport / content).abs() < 0.01);
        assert_eq!(thumb_top, 0.0);

        let max_offset = content - viewport;
        let (thumb_height, thumb_top) = scrollbar_geometry(viewport, content, -max_offset);
        assert!((thumb_top + thumb_height - viewport).abs() < 0.01);

        // Content that fits the viewport fills the track.
        assert_eq!(
            scrollbar_geometry(viewport, viewport, -10.0),
            (viewport, 0.0)
        );
    }

    #[test]
    fn startup_discovered_cwd_repo_wins_and_reports_change() {
        let repos = vec![PathBuf::from("/stored")];
        let (initial, active, changed) = resolve_startup_repository(
            Some(PathBuf::from("/cwd-repo")),
            &repos,
            Some(Path::new("/stored")),
            |_| true,
            Path::new("/fallback"),
        );
        assert_eq!(initial, PathBuf::from("/cwd-repo"));
        assert_eq!(active, Some(PathBuf::from("/cwd-repo")));
        assert!(changed);
    }

    #[test]
    fn startup_restores_persisted_active_without_change() {
        let repos = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        let (initial, active, changed) = resolve_startup_repository(
            None,
            &repos,
            Some(Path::new("/b")),
            |_| true,
            Path::new("/fallback"),
        );
        assert_eq!(initial, PathBuf::from("/b"));
        assert_eq!(active, Some(PathBuf::from("/b")));
        assert!(!changed);
    }

    #[test]
    fn startup_missing_active_falls_back_to_first_existing() {
        let repos = vec![PathBuf::from("/missing"), PathBuf::from("/a")];
        let exists = |candidate: &Path| candidate == Path::new("/a");
        let (initial, active, changed) = resolve_startup_repository(
            None,
            &repos,
            Some(Path::new("/missing")),
            exists,
            Path::new("/fallback"),
        );
        assert_eq!(initial, PathBuf::from("/a"));
        assert_eq!(active, Some(PathBuf::from("/a")));
        assert!(changed);
    }

    #[test]
    fn startup_empty_list_uses_fallback_without_active() {
        let (initial, active, changed) =
            resolve_startup_repository(None, &[], None, |_| true, Path::new("/fallback"));
        assert_eq!(initial, PathBuf::from("/fallback"));
        assert_eq!(active, None);
        assert!(!changed);
    }

    #[test]
    fn embedded_assets_serve_the_header_svgs() {
        use gpui::AssetSource as _;
        let assets = EmbeddedAssets;
        let logo = assets
            .load("icons/fgcommit.svg")
            .expect("logo load must succeed")
            .expect("logo asset must exist");
        assert!(logo.starts_with(b"<svg"));
        let folder = assets
            .load("icons/folder-open.svg")
            .expect("folder icon load must succeed")
            .expect("folder icon asset must exist");
        assert!(folder.starts_with(b"<svg"));
        let sidebar = assets
            .load("icons/repo-sidebar.svg")
            .expect("sidebar icon load must succeed")
            .expect("sidebar icon asset must exist");
        assert!(sidebar.starts_with(b"<svg"));
        let remote = assets
            .load("icons/remote.svg")
            .expect("remote icon load must succeed")
            .expect("remote icon asset must exist");
        assert!(remote.starts_with(b"<svg"));
        assert!(
            assets
                .load("icons/missing.svg")
                .expect("missing load must succeed")
                .is_none()
        );
        for icon in [
            "icons/chevron-down.svg",
            "icons/gear.svg",
            "icons/arrow-up.svg",
            "icons/arrow-down.svg",
            "icons/check.svg",
        ] {
            let loaded = assets
                .load(icon)
                .expect("panel icon load must succeed")
                .expect("panel icon asset must exist");
            assert!(loaded.starts_with(b"<svg"), "icon {icon}");
        }
        assert_eq!(
            assets
                .list("icons/")
                .expect("asset list must succeed")
                .len(),
            9
        );
    }

    #[test]
    fn spinner_glyph_cycles_through_frames() {
        assert_eq!(SPINNER_FRAMES.len(), 10);
        assert_eq!(spinner_glyph(0), SPINNER_FRAMES[0]);
        assert_eq!(spinner_glyph(SPINNER_FRAMES.len()), SPINNER_FRAMES[0]);
    }

    #[test]
    fn unchanged_tabs_stay_quiet_on_automatic_poll() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(dir.path().join("demo.txt"), "one\n").expect("write must work");
        let mut state = AppState::new(dir.path().to_path_buf());
        state.tabs.push(loaded_tab(dir.path(), "demo.txt"));
        assert!(open_tab_refresh_paths(&state).is_empty());
    }

    #[test]
    fn changed_clean_tab_reloads_diff_and_content() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(dir.path().join("demo.txt"), "one\n").expect("write must work");
        let mut state = AppState::new(dir.path().to_path_buf());
        state.tabs.push(loaded_tab(dir.path(), "demo.txt"));
        std::fs::write(dir.path().join("demo.txt"), "one\ntwo\n").expect("write must work");
        let refresh = open_tab_refresh_paths(&state);
        assert_eq!(refresh.len(), 1);
        assert_eq!(refresh[0].path, PathBuf::from("demo.txt"));
        assert!(
            refresh[0].needs_content,
            "clean tab reloads diff and content"
        );
    }

    #[test]
    fn changed_dirty_tab_is_marked_diff_only() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(dir.path().join("demo.txt"), "one\n").expect("write must work");
        let mut state = AppState::new(dir.path().to_path_buf());
        let mut tab = loaded_tab(dir.path(), "demo.txt");
        tab.insert_extra_at(0, 0, "unsaved".to_string());
        assert!(tab.is_dirty());
        state.tabs.push(tab);
        std::fs::write(dir.path().join("demo.txt"), "one\ntwo\n").expect("write must work");
        let refresh = open_tab_refresh_paths(&state);
        assert_eq!(refresh.len(), 1);
        assert!(!refresh[0].needs_content, "dirty tab reloads diff only");
    }

    #[test]
    fn manual_refresh_reloads_unchanged_tabs() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(dir.path().join("demo.txt"), "one\n").expect("write must work");
        let mut state = AppState::new(dir.path().to_path_buf());
        state.tabs.push(loaded_tab(dir.path(), "demo.txt"));
        state.force_tab_refresh = true;
        let refresh = open_tab_refresh_paths(&state);
        assert_eq!(refresh.len(), 1);
        assert!(refresh[0].needs_content);
    }

    #[test]
    fn tabs_still_loading_are_skipped() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(dir.path().join("demo.txt"), "one\n").expect("write must work");
        let mut state = AppState::new(dir.path().to_path_buf());
        state.tabs.push(DiffTab::new(PathBuf::from("demo.txt")));
        state.force_tab_refresh = true;
        assert!(open_tab_refresh_paths(&state).is_empty());
    }

    #[test]
    fn commit_options_toggle_and_close() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        assert!(!state.commit_options_open);
        state.toggle_commit_options();
        assert!(state.commit_options_open);
        state.toggle_commit_options();
        assert!(!state.commit_options_open);
        state.toggle_commit_options();
        state.close_commit_options();
        assert!(!state.commit_options_open);
    }

    #[test]
    fn stale_close_timer_does_not_close_menu() {
        assert!(should_close_menu(3, 3, false));
        assert!(!should_close_menu(2, 3, false));
        assert!(!should_close_menu(3, 3, true));
    }

    #[test]
    fn menu_offset_keeps_margin_and_stays_on_screen() {
        let window = gpui::size(gpui::px(1280.), gpui::px(800.));
        let (x, y) = menu_offset(gpui::Point::new(gpui::px(0.), gpui::px(0.)), window);
        assert!(x >= 8.0 && y >= 8.0);
        let (x, y) = menu_offset(gpui::Point::new(gpui::px(200.), gpui::px(150.)), window);
        assert!((x - 204.0).abs() < f32::EPSILON);
        assert!((y - 154.0).abs() < f32::EPSILON);
        let (x, y) = menu_offset(gpui::Point::new(gpui::px(5000.), gpui::px(5000.)), window);
        assert!(x <= 1280.0 - 300.0 && y <= 800.0 - 360.0);
    }

    #[test]
    fn stats_offset_clamps_card_to_window() {
        let window = gpui::size(gpui::px(1280.), gpui::px(800.));
        let (x, y) = stats_offset(gpui::Point::new(gpui::px(100.), gpui::px(90.)), window);
        assert!((x - 104.0).abs() < f32::EPSILON);
        assert!((y - 94.0).abs() < f32::EPSILON);
        let (x, y) = stats_offset(gpui::Point::new(gpui::px(5000.), gpui::px(5000.)), window);
        assert!(x <= 1280.0 - crate::theme::CHANGES_STATS_CARD_WIDTH);
        assert!(y <= 800.0 - crate::theme::CHANGES_STATS_CARD_HEIGHT);
    }

    #[test]
    fn stash_editor_opens_closes_and_tracks_input() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.open_stash_editor();
        assert!(state.stash_editor_open);
        assert!(!state.commit_options_open);
        state.set_stash_message("my stash".to_string());
        assert_eq!(state.stash_message, "my stash");
        let before = state.stash_include_untracked;
        state.toggle_stash_include_untracked();
        assert_eq!(state.stash_include_untracked, !before);
        state.close_stash_editor();
        assert!(!state.stash_editor_open);
    }

    #[test]
    fn stash_list_open_load_and_close() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.open_stash_list();
        assert!(state.stash_list_open);
        assert!(state.stash_list_loading);
        let entry = crate::git::StashEntry {
            index: 0,
            message: "my stash".to_string(),
            oid: "abc123".to_string(),
        };
        assert!(state.apply_stash_list_loaded(Ok(vec![entry])).is_ok());
        assert!(!state.stash_list_loading);
        assert_eq!(state.stash_list.len(), 1);
        state.close_stash_list();
        assert!(!state.stash_list_open);
    }

    #[test]
    fn escape_closes_overlays_and_toast() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.open_stash_list();
        assert!(state.stash_list_open);
        assert!(state.stash_list_loading);
        state.set_toast("prompt".to_string(), crate::app::state::ToastKind::Info);
        state.close_overlays_escape();
        assert!(!state.stash_list_open);
        assert!(!state.stash_list_loading);
        assert!(state.toast.is_none());
    }

    #[test]
    fn history_menu_open_hover_and_expire_flow() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let pos = gpui::Point::new(gpui::px(10.), gpui::px(20.));
        state.open_history_menu("abc123".to_string(), pos);
        assert_eq!(
            state.history_context_menu.as_ref().map(|m| m.oid.as_str()),
            Some("abc123")
        );
        assert!(!state.menu_hovered);
        state.hover_history_menu();
        assert!(state.menu_hovered);
        let seq = state.unhover_history_menu();
        assert!(!state.menu_hovered);
        assert!(should_close_menu(
            seq,
            state.menu_close_seq,
            state.menu_hovered
        ));
        state.expire_history_menu();
        assert!(state.history_context_menu.is_none());
    }

    #[test]
    fn changes_stats_hover_anchor_and_pin_flow() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let pos = gpui::Point::new(gpui::px(30.), gpui::px(40.));
        // Hovering the button records the anchor but does not open yet;
        // the delayed-open timer shows the card at that anchor.
        let open_seq = state.hover_changes_stats_button(pos);
        assert!(state.changes_stats_button_hovered);
        assert!(!state.changes_stats_visible);
        assert_eq!(state.changes_stats_anchor, Some(pos));
        assert_eq!(open_seq, state.changes_stats_hover_seq);
        state.move_changes_stats_anchor(gpui::Point::new(gpui::px(35.), gpui::px(45.)));
        state.show_changes_stats(state.changes_stats_anchor.expect("anchor recorded"));
        assert!(state.changes_stats_visible);
        // Once visible the anchor is fixed: moves no longer follow.
        state.move_changes_stats_anchor(gpui::Point::new(gpui::px(90.), gpui::px(90.)));
        assert_eq!(
            state.changes_stats_anchor,
            Some(gpui::Point::new(gpui::px(35.), gpui::px(45.)))
        );
        // Leaving the button does not close a card the cursor moved onto.
        state.hover_changes_stats_card();
        let close_seq = state.unhover_changes_stats_button();
        assert!(state.changes_stats_hovered());
        assert!(!should_close_menu(
            close_seq,
            state.changes_stats_hover_seq,
            state.changes_stats_hovered()
        ));
        // Clicking pins the card: it survives hover expiry...
        state.pin_changes_stats(pos);
        assert!(state.changes_stats_pinned);
        state.unhover_changes_stats_card();
        state.expire_changes_stats();
        assert!(state.changes_stats_visible);
        // ...until unpinned with nothing hovered.
        state.unpin_changes_stats();
        assert!(!state.changes_stats_pinned);
        assert!(!state.changes_stats_visible);
        // Escape hides a pinned card too.
        state.pin_changes_stats(pos);
        state.close_overlays_escape();
        assert!(!state.changes_stats_visible);
        assert!(!state.changes_stats_pinned);
    }

    #[test]
    fn changes_stats_unpin_while_hovered_closes_card() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let pos = gpui::Point::new(gpui::px(30.), gpui::px(40.));
        state.hover_changes_stats_button(pos);
        state.pin_changes_stats(pos);
        assert!(state.changes_stats_visible);
        // The second click closes the card even though the cursor is
        // still over the button...
        state.unpin_changes_stats();
        assert!(!state.changes_stats_pinned);
        assert!(!state.changes_stats_visible);
        assert!(state.changes_stats_button_hovered);
        // ...and it only reopens on a fresh hover enter after leaving.
        state.unhover_changes_stats_button();
        state.hover_changes_stats_button(pos);
        state.show_changes_stats(pos);
        assert!(state.changes_stats_visible);
        state.unhover_changes_stats_button();
        let seq = state.changes_stats_hover_seq;
        assert!(should_close_menu(
            seq,
            state.changes_stats_hover_seq,
            state.changes_stats_hovered()
        ));
        state.expire_changes_stats();
        assert!(!state.changes_stats_visible);
    }
}
