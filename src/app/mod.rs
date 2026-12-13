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
pub mod state;

pub use state::{AppState, ToastKind};

use crate::app::diff_view::{
    DiffViewItem, InlineItem, build_inline_items, collapse_diff_lines, inline_gap_range,
};
use crate::app::state::{DiffTab, HistoricCommitView, RowKey};
use crate::git::{
    CommitDetails, DiffLine, DiffLineKind, FileStatus, HistoricFile, is_binary_diff,
    is_truncated_diff,
};
use crate::theme;
use crate::widgets::text_area::TextAreaView;
use crate::widgets::text_field::{TextFieldEvent, TextFieldView};
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, Entity, FocusHandle, Focusable, KeyBinding,
    MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Size, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, actions, div, prelude::*, px, size,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

actions!(fgcommit_app, [QuitApp, CloseOverlays]);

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

/// Clamp a cursor position to a menu offset that stays on screen.
///
/// Keeps a small margin from the top-left corner and leaves room for
/// the menu card at the right/bottom edges (master `menu_offset`,
/// generalized from the fixed 1280x800 default to the live window size).
fn menu_offset(position: Point<Pixels>, window_size: Size<Pixels>) -> (f32, f32) {
    const MENU_WIDTH: f32 = 300.0;
    const MENU_HEIGHT: f32 = 480.0;
    const MARGIN: f32 = 8.0;
    let max_x = (f32::from(window_size.width) - MENU_WIDTH).max(MARGIN);
    let max_y = (f32::from(window_size.height) - MENU_HEIGHT).max(MARGIN);
    let x = (f32::from(position.x) + 4.0).max(MARGIN).min(max_x);
    let y = (f32::from(position.y) + 4.0).max(MARGIN).min(max_y);
    (x, y)
}

/// A history context-menu action to run on the background executor.
#[derive(Debug, Clone)]
enum HistoryOp {
    Checkout(String),
    Reset(String),
    Revert(String),
    Branch(String, String),
}

/// Pending tooltip: text and anchor captured from the hovered widget.
#[derive(Debug, Clone)]
struct TooltipData {
    text: String,
    pos: Point<Pixels>,
    since: Instant,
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
/// origin (when the change list knows one).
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
    /// Focus handle of the root container, so Escape reaches the
    /// overlay-close action from any focused descendant.
    root_focus: FocusHandle,
    /// Whether the Changes statistics card is expanded.
    stats_open: bool,
    /// Pending/visible tooltip (raw GPUI has no tooltip element).
    tooltip: Option<TooltipData>,
    tooltip_shown: bool,
    /// Per-row inline editors keyed by (tab path, row key). Entities
    /// persist across re-renders so caret/focus/selection survive;
    /// `DiffTab::row_contents` mirrors their text into the model.
    row_editors: HashMap<(PathBuf, RowKey), Entity<TextFieldView>>,
    /// Row editor to focus on the next render (focus needs a Window,
    /// which event-time handlers do not have).
    pending_focus: Option<Entity<TextFieldView>>,
    /// The 2-second polling loop; held so dropping it cannot cancel it.
    _poll_task: Option<Task<()>>,
}

impl AppView {
    fn new(cx: &mut Context<Self>) -> Self {
        let repo_path = crate::git::default_repo_path();
        log::info!("starting with repository {}", repo_path.display());
        let title_input = cx.new(|cx| TextFieldView::new(cx, "Commit title (required)..."));
        let body_input = cx.new(|cx| TextAreaView::new(cx, "Extended description (optional)..."));
        let stash_message_input = cx.new(|cx| TextFieldView::new(cx, "Message (optional)..."));
        let branch_name_input = cx.new(|cx| TextFieldView::new(cx, "New branch name..."));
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
        let mut view = Self {
            state: AppState::new(repo_path),
            title_input,
            body_input,
            stash_message_input,
            branch_name_input,
            root_focus: cx.focus_handle(),
            stats_open: false,
            tooltip: None,
            tooltip_shown: false,
            row_editors: HashMap::new(),
            pending_focus: None,
            _poll_task: None,
        };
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
            match view.update(cx, |view, cx| {
                if view.state.show_working_if_current(seq) {
                    cx.notify();
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while showing working indicator: {err:#}"),
            }
        })
        .detach();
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

    /// Tooltip hover tracking: remember text/position, restarting the
    /// delay only when the hovered widget changes.
    fn tooltip_hover(&mut self, text: String, pos: Point<Pixels>, cx: &mut Context<Self>) {
        match self.tooltip.as_mut() {
            Some(current) if current.text == text => {
                current.pos = pos;
                if self.tooltip_shown {
                    cx.notify();
                }
            }
            _ => {
                self.tooltip = Some(TooltipData {
                    text,
                    pos,
                    since: Instant::now(),
                });
                self.tooltip_shown = false;
            }
        }
    }

    fn tooltip_exit(&mut self, cx: &mut Context<Self>) {
        if self.tooltip.take().is_some() && self.tooltip_shown {
            self.tooltip_shown = false;
            cx.notify();
        } else {
            self.tooltip_shown = false;
        }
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
        let background = cx.background_spawn(async move {
            match crate::git::load_status(&repo_path) {
                Ok(files) => Ok(files),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| match result {
                Ok(files) => {
                    if manual {
                        view.state.clear_busy();
                    }
                    if files != view.state.files {
                        view.state.invalidate_changes_stats();
                    }
                    view.state.files = files;
                    view.state.prune_cache();
                    view.state.prune_tabs();
                    if let Some(pending) = view.state.pending_discard.as_ref()
                        && !view.state.files.iter().any(|f| &f.path == pending)
                    {
                        view.state.pending_discard = None;
                    }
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
                    }
                    view.show_error(message, cx);
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying status: {err:#}"),
            }
        })
        .detach();
    }

    /// Poll the repository every 2 seconds (cheap `git status`) and
    /// advance the working spinner while it is visible.
    fn start_poll_loop(&mut self, cx: &mut Context<Self>) {
        self._poll_task = Some(cx.spawn(async move |view, cx| {
            let mut last_poll = Instant::now();
            loop {
                cx.background_executor().timer(SPINNER_INTERVAL).await;
                let due = last_poll.elapsed() >= POLL_INTERVAL;
                if due {
                    last_poll = Instant::now();
                }
                match view.update(cx, |view, cx| {
                    if view.state.working_visible {
                        view.state.advance_spinner();
                        cx.notify();
                    }
                    if !view.tooltip_shown
                        && view
                            .tooltip
                            .as_ref()
                            .is_some_and(|tip| tip.since.elapsed() >= TOOLTIP_DELAY)
                    {
                        view.tooltip_shown = true;
                        cx.notify();
                    }
                    if due {
                        view.refresh_status(cx, false);
                    }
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
        let background = cx.background_spawn(async move {
            match crate::git::load_diff(&repo_path, old_path.as_deref(), &path) {
                Ok(lines) => Ok(lines),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
                view.apply_diff_loaded(&msg_path, result, cx);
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
        result: Result<Vec<DiffLine>, String>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(lines) => {
                self.state
                    .diff_cache
                    .insert(path.to_path_buf(), lines.clone());
                if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
                    && let Some(tab) = self.state.tabs.get_mut(tab_index)
                {
                    tab.diff_lines = lines;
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
        self.spawn_bg(
            cx,
            move || crate::git::load_text_content(&repo_path, &path).map_err(|e| format!("{e:#}")),
            move |view, result, cx| view.apply_content_loaded(&msg_path, result, cx),
        );
    }

    fn apply_content_loaded(
        &mut self,
        path: &Path,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        // Path-based lookup: tab indexes may have shifted while loading.
        let tab_index = self.state.find_tab(&path.to_path_buf());
        let repo_path = self.state.repo_path.clone();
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
                        tab.snapshot_disk_state(&repo_path);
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
                        tab.snapshot_disk_state(&repo_path);
                    }
                }
            }
        }
        self.sync_row_editors(path, cx, false);
        cx.notify();
    }

    /// Open (or activate) the diff tab for a changed file.
    fn open_file(&mut self, index: usize, cx: &mut Context<Self>) {
        self.state.show_working_copy();
        let file = match self.state.files.get(index) {
            Some(file) => file.clone(),
            None => return,
        };
        let path = file.path.clone();
        let old_path = file.old_path().map(|p| p.to_path_buf());
        if let Some(tab_index) = self.state.find_tab(&path) {
            self.state.active_tab = Some(tab_index);
            cx.notify();
            return;
        }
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

    fn toggle_diff_gap(&mut self, tab_index: usize, gap_index: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.state.tabs.get_mut(tab_index)
            && !tab.expanded_gaps.remove(&gap_index)
        {
            tab.expanded_gaps.insert(gap_index);
        }
        cx.notify();
    }

    fn expand_all_gaps(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.state.tabs.get_mut(tab_index) {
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
        cx.notify();
    }

    fn collapse_all_gaps(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.state.tabs.get_mut(tab_index) {
            tab.expanded_gaps.clear();
        }
        cx.notify();
    }

    fn select_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.state.tabs.len() {
            self.state.show_working_copy();
            self.state.active_tab = Some(index);
            cx.notify();
        }
    }

    fn close_tab(&mut self, index: usize, cx: &mut Context<Self>) {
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
        let background = cx.background_spawn(async move {
            match crate::git::load_history(&repo_path, limit) {
                Ok(commits) => Ok(commits),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| match result {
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
            .saturating_add(crate::git::history::HISTORY_PAGE_SIZE);
        self.state.clear_toast();
        self.load_history(cx, true);
    }

    fn history_clicked(&mut self, oid: String, cx: &mut Context<Self>) {
        if let Some(index) = self.state.find_history_tab(&oid) {
            self.state.active_history_tab = Some(index);
            cx.notify();
            return;
        }
        if let Some(cached) = self.state.history_cache.get(&oid) {
            let view = HistoricCommitView {
                details: cached.details.clone(),
                open_file: cached.open_file.clone(),
                file_diffs: cached.file_diffs.clone(),
                loading_diff: false,
                expanded_gaps: cached.expanded_gaps.clone(),
            };
            self.state.history_tabs.push(view);
            self.state.active_history_tab = Some(self.state.history_tabs.len().saturating_sub(1));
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
        let background = cx.background_spawn(async move {
            match crate::git::load_commit_details(&repo_path, &oid) {
                Ok(details) => Ok(details),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
                view.apply_commit_details(&msg_oid, result, cx);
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
        result: Result<CommitDetails, String>,
        cx: &mut Context<Self>,
    ) {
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
        if let Some(selected) = self.state.active_history_mut() {
            selected.open_file = Some(path.clone());
            selected.loading_diff = !cached;
        }
        if !cached {
            let repo_path = self.state.repo_path.clone();
            let msg_oid = oid.clone();
            let msg_path = path.clone();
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
                    view.apply_history_diff(&msg_oid, &msg_path, result, cx);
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
        result: Result<Vec<DiffLine>, String>,
        cx: &mut Context<Self>,
    ) {
        let tab_index = match self.state.find_history_tab(oid) {
            Some(index) => index,
            None => return,
        };
        match result {
            Ok(lines) => {
                if let Some(tab) = self.state.history_tabs.get_mut(tab_index) {
                    tab.file_diffs.insert(path.to_path_buf(), lines);
                    tab.loading_diff = false;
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
                if let Some(tab) = self.state.history_tabs.get_mut(tab_index) {
                    tab.loading_diff = false;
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

    fn select_history_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.state.history_tabs.len() {
            self.state.active_history_tab = Some(index);
            cx.notify();
        }
    }

    fn close_history_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.state.close_history_tab(index);
        cx.notify();
    }

    fn back_to_working_copy(&mut self, cx: &mut Context<Self>) {
        self.state.show_working_copy();
        cx.notify();
    }

    // -- Statistics ------------------------------------------------------------

    fn toggle_stats(&mut self, cx: &mut Context<Self>) {
        self.stats_open = !self.stats_open;
        if self.stats_open && !self.state.changes_stats_loading {
            self.load_stats(cx);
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
        let background = cx.background_spawn(async move {
            match crate::git::compute_changes_stats(&repo_path) {
                Ok(stats) => Ok(stats),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| {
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
        let dialog = rfd::FileDialog::new()
            .set_title("Open git repository")
            .set_parent(window);
        let background = cx.background_spawn(async move {
            match dialog.pick_folder() {
                Some(picked) => match crate::git::discover_repo(&picked) {
                    Ok(workdir) => Ok(Some(workdir)),
                    Err(err) => Err(format!("{err:#}")),
                },
                None => Ok(None),
            }
        });
        cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| match result {
                Ok(Some(workdir)) => {
                    log::info!("switching repository to {}", workdir.display());
                    let state = &mut view.state;
                    state.repo_path = workdir;
                    state.files.clear();
                    state.tabs.clear();
                    state.active_tab = None;
                    view.row_editors.clear();
                    view.pending_focus = None;
                    state.diff_cache.clear();
                    state.history.clear();
                    state.history_cache.clear();
                    state.history_tabs.clear();
                    state.show_working_copy();
                    state.clear_toast();
                    state.confirm_discard = false;
                    state.commit_options_open = false;
                    state.pending_discard = None;
                    state.history_context_menu = None;
                    state.pending_history_reset = None;
                    state.new_branch_name.clear();
                    state.stash_editor_open = false;
                    state.stash_message.clear();
                    state.stash_list_open = false;
                    state.stash_list_loading = false;
                    state.stash_list.clear();
                    state.pending_stash_drop = None;
                    state.force_tab_refresh = false;
                    state.invalidate_changes_stats();
                    state.changes_stats_loading = false;
                    view.stats_open = false;
                    cx.notify();
                    view.refresh_status(cx, true);
                    view.load_history(cx, false);
                }
                Ok(None) => log::info!("folder picker cancelled by user"),
                Err(message) => {
                    log::error!("opening repository failed: {message}");
                    view.show_error(format!("Open failed: {message}"), cx);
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

    fn commit_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.pending_discard = None;
        if !self.state.can_commit() {
            self.show_error(
                "Add a commit title and stage at least one file.".to_string(),
                cx,
            );
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let title = self.state.commit_title.clone();
        let body = self.state.commit_body.clone();
        self.spawn_bg(
            cx,
            move || crate::git::create_commit(&repo, &title, &body).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_commit_finished(result, cx),
        );
    }

    fn apply_commit_finished(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
        self.state.clear_busy();
        match result {
            Ok(id) => {
                let short: String = id.chars().take(8).collect();
                log::info!("commit created: {id}");
                self.title_input
                    .update(cx, |input, cx| input.set_text("", cx));
                self.body_input
                    .update(cx, |input, cx| input.set_text("", cx));
                self.state.commit_title.clear();
                self.state.commit_body.clear();
                self.state.diff_cache.clear();
                self.state.tabs.clear();
                self.state.active_tab = None;
                self.state.show_working_copy();
                self.state.commit_options_open = false;
                self.show_success(format!("Committed {short}"), cx);
                self.refresh_status(cx, false);
                self.load_history(cx, false);
            }
            Err(message) => self.show_error(message, cx),
        }
        cx.notify();
    }

    // -- Stage / unstage / discard --------------------------------------------

    fn stage_file_at(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.pending_discard = None;
        let Some(file) = self.state.files.get(index).cloned() else {
            return;
        };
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

    fn unstage_file_at(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        self.state.pending_discard = None;
        let Some(file) = self.state.files.get(index).cloned() else {
            return;
        };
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
        self.state.pending_discard = None;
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

    fn discard_file_at(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        let Some(file) = self.state.files.get(index).cloned() else {
            return;
        };
        let path = file.path.clone();
        if !self.state.arm_discard_file(path) {
            cx.notify();
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_file = file.clone();
        self.spawn_bg(
            cx,
            move || crate::git::discard_status(&repo, &file).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_discard_file_finished(msg_file, result, cx),
        );
    }

    fn apply_discard_file_finished(
        &mut self,
        file: FileStatus,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_busy();
        self.state.pending_discard = None;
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

    fn discard_all_pressed(&mut self, cx: &mut Context<Self>) {
        // The menu item owns this click: the root click-outside handler
        // must not close the menu before the two-step arm applies.
        cx.stop_propagation();
        if self.state.busy {
            return;
        }
        if !self.state.arm_discard_all() {
            cx.notify();
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        self.spawn_bg(
            cx,
            move || crate::git::discard_all_changes(&repo).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_discard_all_finished(result, cx),
        );
    }

    fn apply_discard_all_finished(&mut self, result: Result<(), String>, cx: &mut Context<Self>) {
        self.state.clear_busy();
        self.state.pending_discard = None;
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
        self.state.pending_discard = None;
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
        self.state.pending_discard = None;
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
        self.state.pending_discard = None;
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
        self.state.pending_discard = None;
        self.state.pending_stash_drop = None;
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_stash_entry(cx, index, false);
    }

    fn drop_stash_requested(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        if !self.state.arm_drop_stash(index) {
            cx.notify();
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_stash_entry(cx, index, true);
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
        self.state.pending_stash_drop = None;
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
        self.spawn_bg(
            cx,
            move || crate::git::list_stashes(&repo).map_err(|e| format!("{e:#}")),
            |view, result, cx| {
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

    fn cancel_discard_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.cancel_discard();
        cx.notify();
    }

    fn dismiss_toast_pressed(&mut self, cx: &mut Context<Self>) {
        self.state.cancel_discard();
        cx.notify();
    }

    /// Click-outside close for the commit-options menu (root handler):
    /// any left click that reaches the root closes it. Menu item clicks
    /// stop propagation and close it through their own semantics.
    fn root_mouse_down_pressed(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.commit_options_open {
            self.state.close_commit_options();
            cx.notify();
        }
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

    fn reset_requested(&mut self, oid: String, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.arm_history_reset(oid);
        cx.notify();
    }

    fn reset_confirmed_pressed(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let Some(oid) = self.state.take_history_reset() else {
            return;
        };
        self.state.close_history_menu();
        self.state.clear_toast();
        self.begin_busy(cx);
        self.spawn_history_action(cx, HistoryOp::Reset(oid));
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
        self.state.pending_history_reset = None;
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

    fn stage_tab(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let Some(path) = self.state.tabs.get(tab_index).map(|t| t.path.clone()) else {
            return;
        };
        if self.state.tabs.get(tab_index).is_some_and(|t| t.is_dirty()) {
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
        self.state.pending_discard = None;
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

    fn unstage_tab(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        let Some(path) = self.state.tabs.get(tab_index).map(|t| t.path.clone()) else {
            return;
        };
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
        self.state.pending_discard = None;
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

    fn discard_tab(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.state.show_working_copy();
        let Some(path) = self.state.tabs.get(tab_index).map(|t| t.path.clone()) else {
            return;
        };
        let Some(file) = self
            .state
            .files
            .iter()
            .find(|file| file.path == path)
            .cloned()
        else {
            return;
        };
        if !self.state.arm_discard_file(path) {
            cx.notify();
            return;
        }
        self.state.clear_toast();
        self.begin_busy(cx);
        let repo = self.state.repo_path.clone();
        let msg_file = file.clone();
        self.spawn_bg(
            cx,
            move || crate::git::discard_status(&repo, &file).map_err(|e| format!("{e:#}")),
            |view, result, cx| view.apply_discard_file_finished(msg_file, result, cx),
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
                Some(tab) => tab.row_contents.keys().copied().collect(),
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
    fn add_line_pressed(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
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
    fn revert_tab_edits(&mut self, tab_index: usize, cx: &mut Context<Self>) {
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
    fn save_tab(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        if self.state.busy {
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
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pick_folder(window, cx);
    }

    fn on_refresh_status_clicked(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_status(cx, true);
    }

    fn on_refresh_history_clicked(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_history(cx);
    }
}

// ---------------------------------------------------------------------------
// Shared little elements
// ---------------------------------------------------------------------------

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
    H: Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
{
    let (bg, fg, border) = if danger {
        (
            theme::danger_button_color(false, false, disabled),
            theme::danger_button_text(false, false, disabled),
            Some(theme::danger_button_border()),
        )
    } else {
        (
            theme::soft_button_color(false, false, disabled),
            if disabled {
                theme::text_muted()
            } else {
                theme::text_primary()
            },
            Some(theme::border_color()),
        )
    };
    let mut button = div()
        .id(id)
        .w_full()
        .px_3()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(bg)
        .text_color(fg)
        .text_size(px(theme::TEXT_SIZE_BODY))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, handler)
        .child(label);
    if let Some(border_color) = border {
        button = button.border_1().border_color(border_color);
    }
    button
}

/// Invisible full-screen backdrop that dismisses overlays on click
/// (master pattern: menu items sit above it and never reach it).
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

/// Accent "Open repo..." header button.
fn open_button() -> gpui::Stateful<gpui::Div> {
    div()
        .id("open-repo")
        .px_3()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(theme::accent())
        .text_color(theme::text_on_accent())
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .cursor_pointer()
        .child("Open repo...")
}

/// Refresh icon button (changes/history headers); dimmed while busy.
fn refresh_icon_button(id: &'static str, busy: bool) -> gpui::Stateful<gpui::Div> {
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
        .text_size(px(theme::TEXT_SIZE_TITLE))
        .cursor_pointer()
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
    hidden_count: usize,
    old_start: Option<u32>,
    old_end: Option<u32>,
    new_start: Option<u32>,
    new_end: Option<u32>,
    handler: H,
) -> AnyElement
where
    H: Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
{
    let range = match (old_start, old_end, new_start, new_end) {
        (Some(old_a), Some(old_b), Some(new_a), Some(new_b)) => {
            format!(" (old {old_a}-{old_b}, new {new_a}-{new_b})")
        }
        _ => String::new(),
    };
    let label = format!("Show {hidden_count} hidden lines{range}");
    div()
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
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, handler)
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
    H: Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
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
                .text_color(theme::text_muted())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(line.content.clone()),
        )
        .into_any_element()
}

/// Read-only removed anchor row (master `removed_anchor_row`).
fn removed_anchor_row(line: &DiffLine) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .w_full()
        .px_2()
        .py(px(2.))
        .rounded(px(theme::RADIUS_DIFF_ROW))
        .bg(theme::removed_background())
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
        .child(
            div()
                .w(px(14.))
                .text_center()
                .text_color(theme::status_color(crate::git::FileChangeKind::Deleted))
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child("-"),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(theme::text_primary())
                .text_size(px(theme::TEXT_SIZE_BUTTON))
                .child(line.content.clone()),
        )
        .into_any_element()
}

impl AppView {
    /// Wrap an icon/button element with the owned delayed tooltip
    /// (master hover texts): tracks hover position, shows after
    /// `TOOLTIP_DELAY`, clears on exit.
    fn with_tooltip(&self, element: AnyElement, text: &str, cx: &Context<Self>) -> AnyElement {
        let entity = cx.entity();
        let tip = text.to_string();
        div()
            .child(element)
            .on_mouse_move(entity_handler(
                entity.clone(),
                move |view, ev: &MouseMoveEvent, _w, cx| {
                    view.tooltip_hover(tip.clone(), ev.position, cx);
                },
            ))
            .on_mouse_exit(entity_handler(entity, |view, _ev, _w, cx| {
                view.tooltip_exit(cx);
            }))
            .into_any_element()
    }

    fn render_commit_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let staged = self.state.staged_count();
        let can_commit = self.state.can_commit();
        let busy = self.state.busy;
        let commit_label = if staged > 0 {
            format!("Commit ({staged})")
        } else {
            "Commit".to_string()
        };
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
            let item_bg = theme::soft_button_color(false, false, busy);
            let item_text = if busy {
                theme::text_muted()
            } else {
                theme::text_primary()
            };
            let discard_label = if self.state.confirm_discard {
                "Click again to confirm discard"
            } else {
                "Discard all changes"
            };
            div()
                .flex()
                .flex_col()
                .gap_1()
                .w_full()
                .p(px(10.))
                .rounded(px(theme::RADIUS_MENU))
                .bg(theme::context_menu_surface())
                .border_1()
                .border_color(theme::border_color())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .w_full()
                        .child(
                            div()
                                .id("stash-changes-menu")
                                .flex_1()
                                .px_3()
                                .py_1()
                                .rounded(px(theme::RADIUS_BUTTON))
                                .bg(item_bg)
                                .text_color(item_text)
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                        view.stash_pressed(cx);
                                    }),
                                )
                                .child("Stash changes"),
                        )
                        .child(
                            div()
                                .id("stash-editor-open")
                                .px_3()
                                .py_1()
                                .rounded(px(theme::RADIUS_BUTTON))
                                .bg(item_bg)
                                .text_color(item_text)
                                .text_size(px(theme::TEXT_SIZE_TITLE))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                        view.open_stash_editor_pressed(cx);
                                    }),
                                )
                                .child("›"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .w_full()
                        .child(
                            div()
                                .id("pop-stash-menu")
                                .flex_1()
                                .px_3()
                                .py_1()
                                .rounded(px(theme::RADIUS_BUTTON))
                                .bg(item_bg)
                                .text_color(item_text)
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                        view.pop_stash_pressed(cx);
                                    }),
                                )
                                .child("Pop stash"),
                        )
                        .child(
                            div()
                                .id("stash-list-open")
                                .px_3()
                                .py_1()
                                .rounded(px(theme::RADIUS_BUTTON))
                                .bg(item_bg)
                                .text_color(item_text)
                                .text_size(px(theme::TEXT_SIZE_TITLE))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                        view.open_stash_list_pressed(cx);
                                    }),
                                )
                                .child("›"),
                        ),
                )
                .child(
                    div()
                        .id("discard-all-menu")
                        .w_full()
                        .px_3()
                        .py_1()
                        .rounded(px(theme::RADIUS_BUTTON))
                        .bg(theme::danger_button_color(false, false, busy))
                        .border_1()
                        .border_color(theme::danger_button_border())
                        .text_color(theme::danger_button_text(false, false, busy))
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.discard_all_pressed(cx);
                            }),
                        )
                        .child(discard_label),
                )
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
            .gap_2()
            .p(px(theme::SPACE_CARD))
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface())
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
                    .child(
                        div()
                            .id("commit-button")
                            .flex_1()
                            .text_center()
                            .px_3()
                            .py(px(9.))
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(commit_bg)
                            .text_color(if can_commit {
                                theme::text_on_accent()
                            } else {
                                theme::text_muted()
                            })
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .when(can_commit, |this| {
                                this.cursor_pointer().on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                        view.commit_pressed(cx);
                                    }),
                                )
                            })
                            .child(commit_label),
                    )
                    .child(
                        div()
                            .id("commit-options-toggle")
                            .px_3()
                            .py(px(9.))
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(if self.state.commit_options_open {
                                theme::accent()
                            } else {
                                theme::accent_split_idle()
                            })
                            .text_color(theme::text_on_accent())
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                    view.commit_options_toggled_pressed(cx);
                                }),
                            )
                            .child(chevron),
                    ),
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

    fn render_stats_card(&self) -> AnyElement {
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
                    .child("Click i to calculate change statistics.")
                    .into_any_element(),
            ),
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .w(px(220.))
            .p_2()
            .rounded(px(theme::RADIUS_INPUT))
            .bg(theme::tooltip_background())
            .border_1()
            .border_color(theme::border_color())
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
            .child(
                div()
                    .id("changes-info")
                    .px_2()
                    .py_1()
                    .rounded(px(theme::RADIUS_ICON_BUTTON))
                    .bg(theme::soft_button_color(false, false, false))
                    .border_1()
                    .border_color(theme::border_color())
                    .text_color(theme::text_primary())
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.toggle_stats(cx);
                        }),
                    )
                    .child("i"),
            )
            .child(div().flex_1())
            .child(
                soft_labeled_button("stage-all", "Stage all".to_string(), busy || files_empty)
                    .on_mouse_down(
                        MouseButton::Left,
                        entity_handler(entity.clone(), |view, _ev, _w, cx| {
                            view.stage_all_pressed(false, cx);
                        }),
                    ),
            )
            .child(
                soft_labeled_button(
                    "unstage-all",
                    "Unstage all".to_string(),
                    busy || files_empty,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    entity_handler(entity.clone(), |view, _ev, _w, cx| {
                        view.stage_all_pressed(true, cx);
                    }),
                ),
            )
            .child(
                self.with_tooltip(
                    refresh_icon_button("refresh-status", busy)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(Self::on_refresh_status_clicked),
                        )
                        .into_any_element(),
                    "Refresh status",
                    cx,
                ),
            );

        let mut column = div().flex().flex_col().gap_1().w_full().child(header);

        if self.stats_open {
            column = column.child(self.render_stats_card());
        }

        if files_empty && !self.stats_open {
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
                            .child("No changes detected."),
                    ),
            );
        }

        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, file) in self.state.files.iter().enumerate() {
            let kind = file.kind;
            let mut actions = div().flex().flex_row().gap_1();
            if file.unstaged {
                actions = actions.child(
                    self.with_tooltip(
                        div()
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
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.stage_file_at(index, cx);
                                }),
                            )
                            .child("+")
                            .into_any_element(),
                        "Stage",
                        cx,
                    ),
                );
            }
            if file.staged {
                actions = actions.child(
                    self.with_tooltip(
                        div()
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
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.unstage_file_at(index, cx);
                                }),
                            )
                            .child("\u{2212}")
                            .into_any_element(),
                        "Unstage",
                        cx,
                    ),
                );
            }
            let discard_armed = self.state.pending_discard.as_ref() == Some(&file.path);
            let (discard_label, discard_tip) = if discard_armed {
                ("?", "Click again to confirm discard")
            } else {
                ("\u{d7}", "Discard changes")
            };
            actions = actions.child(
                self.with_tooltip(
                    div()
                        .px_2()
                        .py_1()
                        .rounded(px(theme::RADIUS_ICON_BUTTON))
                        .bg(theme::danger_button_color(false, false, busy))
                        .border_1()
                        .border_color(theme::danger_button_border())
                        .text_color(theme::danger_button_text(false, false, busy))
                        .text_size(px(theme::TEXT_SIZE_TITLE))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                view.discard_file_at(index, cx);
                            }),
                        )
                        .child(discard_label)
                        .into_any_element(),
                    discard_tip,
                    cx,
                ),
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
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .cursor_pointer()
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .text_color(theme::text_primary())
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.open_file(index, cx);
                                }),
                            )
                            .child(file_path_label(file)),
                    )
                    .child(actions)
                    .into_any_element(),
            );
        }
        column = column.children(rows);

        div()
            .flex()
            .flex_col()
            .p_3()
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface())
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
                    self.with_tooltip(
                        refresh_icon_button("refresh-history", busy)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::on_refresh_history_clicked),
                            )
                            .into_any_element(),
                        "Refresh history",
                        cx,
                    ),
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
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .w_full()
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
                        .on_mouse_move(entity_handler(
                            entity.clone(),
                            |view, ev: &MouseMoveEvent, _w, _cx| {
                                view.state.last_cursor = Some(ev.position);
                            },
                        ))
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                view.history_clicked(oid.clone(), cx);
                            }),
                        )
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
            column = column.children(rows);
            column = column.child(
                div().flex().flex_row().child(
                    soft_labeled_button("load-more-history", "Load more".to_string(), busy)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(Self::on_load_more_history_clicked),
                        ),
                ),
            );
        }

        div()
            .flex()
            .flex_col()
            .p_3()
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border_color())
            .child(column)
            .into_any_element()
    }

    fn on_load_more_history_clicked(
        &mut self,
        _event: &MouseDownEvent,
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
            bar = bar.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(if is_active {
                                theme::tab_active_color()
                            } else {
                                theme::soft_button_color(false, false, false)
                            })
                            .text_color(theme::text_primary())
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.select_tab(index, cx);
                                }),
                            )
                            .child(label),
                    )
                    .child(
                        self.with_tooltip(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(theme::RADIUS_ICON_BUTTON))
                                .text_color(theme::text_muted())
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                        view.close_tab(index, cx);
                                    }),
                                )
                                .child("×")
                                .into_any_element(),
                            "Close",
                            cx,
                        ),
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
            bar = bar.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_BUTTON))
                            .bg(if is_active {
                                theme::tab_active_color()
                            } else {
                                theme::soft_button_color(false, false, false)
                            })
                            .text_color(theme::text_primary())
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.select_history_tab(index, cx);
                                }),
                            )
                            .child(label),
                    )
                    .child(
                        self.with_tooltip(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(theme::RADIUS_ICON_BUTTON))
                                .text_color(theme::text_muted())
                                .text_size(px(theme::TEXT_SIZE_BODY))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                        view.close_history_tab(index, cx);
                                    }),
                                )
                                .child("×")
                                .into_any_element(),
                            "Close",
                            cx,
                        ),
                    ),
            );
        }
        bar.into_any_element()
    }

    /// Editable (or read-only fallback) base-file row.
    fn render_file_row(&self, tab: &DiffTab, base_idx: usize) -> AnyElement {
        let key = RowKey::Base(base_idx);
        let added = tab.added_lines.contains(&base_idx);
        let edited = tab.line_overrides.contains_key(&base_idx);
        let sign_color = if edited {
            theme::accent()
        } else if added {
            theme::status_color(crate::git::FileChangeKind::Added)
        } else {
            theme::text_muted()
        };
        let old_no = tab.old_linenos.get(base_idx).copied().flatten();
        let new_no = u32::try_from(base_idx.saturating_add(1)).ok();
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
            .child(
                div()
                    .w(px(14.))
                    .text_center()
                    .text_color(sign_color)
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .child(if added { "+" } else { " " }.to_string()),
            )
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
                .rounded(px(theme::RADIUS_CARD))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border_color())
                .child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BODY))
                        .text_color(theme::text_muted())
                        .child("Select a file to preview its diff."),
                )
                .into_any_element();
        };
        let tab_index = active.unwrap_or(0);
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
        let discard_armed = self.state.pending_discard.as_ref() == Some(&tab.path);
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

        // Diff-toolbar tab actions (master toolbar): stage/unstage/
        // discard act now; save stays disabled until the Milestone 4
        // inline editor makes tabs dirty-able.
        let icon_btn = |label: &'static str, bg: gpui::Rgba, fg: gpui::Rgba| {
            div()
                .px_2()
                .py_1()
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
        let stage_btn = self.with_tooltip(
            icon_btn(
                "+",
                theme::soft_button_color(false, false, busy),
                if busy {
                    theme::text_muted()
                } else {
                    theme::text_primary()
                },
            )
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.stage_tab(tab_index, cx);
                }),
            )
            .into_any_element(),
            stage_tip,
            cx,
        );
        let unstage_btn = self.with_tooltip(
            icon_btn(
                "\u{2212}",
                theme::soft_button_color(false, false, busy),
                if busy {
                    theme::text_muted()
                } else {
                    theme::text_primary()
                },
            )
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    view.unstage_tab(tab_index, cx);
                }),
            )
            .into_any_element(),
            "Unstage",
            cx,
        );
        let discard_btn = self.with_tooltip(
            div()
                .px_2()
                .py_1()
                .rounded(px(theme::RADIUS_ICON_BUTTON))
                .bg(theme::danger_button_color(false, false, busy))
                .border_1()
                .border_color(theme::danger_button_border())
                .text_color(theme::danger_button_text(false, false, busy))
                .text_size(px(theme::TEXT_SIZE_TITLE))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                        view.discard_tab(tab_index, cx);
                    }),
                )
                .child(if discard_armed { "?" } else { "\u{d7}" })
                .into_any_element(),
            if discard_armed {
                "Click again to confirm discard"
            } else {
                "Discard changes"
            },
            cx,
        );
        let save_enabled = tab.can_edit_inline() && dirty && !busy;
        let save_tip = if !tab.can_edit_inline() {
            "Saving unavailable for this file"
        } else if dirty {
            "Save"
        } else {
            "No unsaved edits"
        };
        let save_btn = self.with_tooltip(
            icon_btn(
                "\u{2193}",
                if save_enabled {
                    theme::accent()
                } else {
                    theme::disabled_surface()
                },
                if save_enabled {
                    theme::text_on_accent()
                } else {
                    theme::text_muted()
                },
            )
            .when(save_enabled, |this| {
                this.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                        view.save_tab(tab_index, cx);
                    }),
                )
            })
            .into_any_element(),
            save_tip,
            cx,
        );

        let loaded_both = tab.diff_loaded && tab.content_loaded;
        let can_edit = tab.can_edit_inline();
        let use_inline = loaded_both
            && tab.content_error.is_none()
            && !(tab.diff_lines.is_empty() && tab.base_lines.is_empty() && !can_edit);
        let make_gap = |gap_index: usize| {
            entity_handler(entity_for_gap.clone(), move |view, _ev, _w, cx| {
                view.toggle_diff_gap(tab_index, gap_index, cx);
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
                            inline_rows.push(removed_anchor_row(line));
                        }
                    }
                    InlineItem::File { base_idx } => {
                        inline_rows.push(self.render_file_row(tab, base_idx));
                    }
                    InlineItem::Extra { anchor, id } => {
                        inline_rows.push(self.render_extra_row(tab, anchor, id));
                    }
                    InlineItem::Gap { gap_index, hidden } => {
                        let (os, oe, ns, ne) = inline_gap_range(tab, &hidden);
                        inline_rows.push(gap_row_element(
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
                    .child(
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
                            .cursor_pointer()
                            .when(expand_enabled, |this| {
                                this.on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                        if all_expanded {
                                            view.collapse_all_gaps(tab_index, cx);
                                        } else {
                                            view.expand_all_gaps(tab_index, cx);
                                        }
                                    }),
                                )
                            })
                            .child(expand_label.to_string()),
                    )
                    .when(unstaged, |this| this.child(stage_btn))
                    .when(staged, |this| this.child(unstage_btn))
                    .child(discard_btn)
                    .child(save_btn),
            )
            .child({
                let mut status_row = div().flex().flex_row().items_center().gap_1().child(
                    div()
                        .text_size(px(theme::TEXT_SIZE_BUTTON))
                        .text_color(theme::text_muted())
                        .child(working_status_text(tab)),
                );
                if dirty && !busy {
                    status_row = status_row.child(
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
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                    view.revert_tab_edits(tab_index, cx);
                                }),
                            )
                            .child("Revert edits"),
                    );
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
                    .children(rows),
            );
            if can_edit && !busy {
                body = body.child(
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
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                view.add_line_pressed(tab_index, cx);
                            }),
                        )
                        .child("+ Add line"),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .p(px(theme::SPACE_CARD))
            .rounded(px(theme::RADIUS_CARD))
            .bg(theme::surface())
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
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(Self::on_back_to_working_copy_clicked),
                )
                .child("← Back to changes")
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
                                .on_mouse_down(
                                    MouseButton::Left,
                                    entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                        view.history_file_clicked(
                                            path.clone(),
                                            old_path.clone(),
                                            cx,
                                        );
                                    }),
                                )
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
            if selected.loading_diff {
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
            .bg(theme::surface())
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
                    .children(rows),
            )
            .into_any_element()
    }

    fn on_back_to_working_copy_clicked(
        &mut self,
        _event: &MouseDownEvent,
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
        let reset_armed = self.state.pending_history_reset.as_ref() == Some(&oid);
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
                if reset_armed {
                    "Confirm reset --hard to here".to_string()
                } else {
                    "Reset current branch here (--hard)".to_string()
                },
                busy,
                true,
                entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                    if reset_armed {
                        view.reset_confirmed_pressed(cx);
                    } else {
                        view.reset_requested(reset_oid.clone(), cx);
                    }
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
                    .child(card),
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
                    .child(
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
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                    view.close_stash_editor_pressed(cx);
                                }),
                            )
                            .child("Cancel"),
                    )
                    .child(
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
                                theme::text_on_accent()
                            })
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                    view.stash_confirmed_pressed(cx);
                                }),
                            )
                            .child("Stash changes"),
                    ),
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
                    .child(card),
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
            let drop_armed = self.state.pending_stash_drop == Some(index);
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
                            .child(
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
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                            view.pop_stash_requested(index, cx);
                                        }),
                                    )
                                    .child("Pop"),
                            )
                            .child(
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
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                            view.drop_stash_requested(index, cx);
                                        }),
                                    )
                                    .child(if drop_armed { "Confirm drop" } else { "Drop" }),
                            ),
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
                .child(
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
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.open_stash_list_pressed(cx);
                            }),
                        )
                        .child("Refresh"),
                )
                .child(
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
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.close_stash_list_pressed(cx);
                            }),
                        )
                        .child("Close"),
                )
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
                    .child(card),
            )
            .into_any_element()
    }

    fn render_tooltip_layer(&self) -> AnyElement {
        let Some(tip) = self.tooltip.as_ref() else {
            return div().into_any_element();
        };
        if !self.tooltip_shown || tip.since.elapsed() < TOOLTIP_DELAY {
            return div().into_any_element();
        }
        div()
            .absolute()
            .left(tip.pos.x + px(12.))
            .top(tip.pos.y + px(12.))
            .px_2()
            .py_1()
            .rounded(px(theme::RADIUS_INPUT))
            .bg(theme::tooltip_background())
            .border_1()
            .border_color(theme::border_color())
            .text_color(theme::text_primary())
            .text_size(px(theme::TEXT_SIZE_BUTTON))
            .child(tip.text.clone())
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

        // Floating toast near the bottom edge (master `toast_overlay`):
        // Cancel appears while any destructive confirmation is armed.
        let toast_element = match self.state.toast.clone() {
            Some(toast) => {
                let (background, border) = theme::toast_colors(toast.kind);
                let show_cancel = self.state.confirm_discard
                    || self.state.pending_discard.is_some()
                    || self.state.pending_history_reset.is_some();
                let mut actions = div().flex().flex_row().gap_1();
                if show_cancel {
                    actions = actions.child(
                        div()
                            .id("toast-cancel")
                            .px_2()
                            .py_1()
                            .rounded(px(theme::RADIUS_ICON_BUTTON))
                            .bg(theme::soft_button_color(false, false, false))
                            .border_1()
                            .border_color(theme::border_color())
                            .text_color(theme::text_primary())
                            .text_size(px(theme::TEXT_SIZE_BUTTON))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                    view.cancel_discard_pressed(cx);
                                }),
                            )
                            .child("Cancel"),
                    );
                }
                actions = actions.child(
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
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), |view, _ev, _w, cx| {
                                view.dismiss_toast_pressed(cx);
                            }),
                        )
                        .child("Dismiss"),
                );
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

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .key_context("AppRoot")
            .track_focus(&self.root_focus)
            .on_action(cx.listener(Self::on_escape_pressed))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(Self::root_mouse_down_pressed),
            )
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
                    .bg(theme::surface())
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .text_color(theme::accent())
                            .child("FGCommit"),
                    )
                    .child(
                        open_button()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_open_clicked)),
                    )
                    .child(
                        div()
                            .text_color(theme::text_muted())
                            .child(format!("Repo: {}", self.state.repo_path.display())),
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
                    ),
            )
            // Body: two panes. The whole left column scrolls as one page.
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
                                    .child(self.render_commit_panel(cx))
                                    .child(self.render_changes(cx))
                                    .child(self.render_history_panel(cx)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .min_h_0()
                            .p_2()
                            .gap_2()
                            .child(self.render_tab_bar(cx))
                            .child(right_body),
                    ),
            )
            .child(toast_element)
            .child(self.render_context_menu_overlay(cx, window_size))
            .child(self.render_stash_editor_overlay(cx))
            .child(self.render_stash_list_overlay(cx))
            .child(self.render_tooltip_layer())
    }
}

/// Embedded taskbar/window icon, rasterized from
/// `packaging/common/fgcommit.svg` into `assets/fgcommit.png`.
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../../assets/fgcommit.png");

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
    gpui_platform::application().run(|cx: &mut App| {
        crate::widgets::text_field::init(cx);
        crate::widgets::text_area::init(cx);
        // GPUI's static Keystroke::parse rejects the secondary modifier
        // alias (it needs parse_with_os); use platform literals instead:
        // Ctrl elsewhere, Cmd on macOS.
        #[cfg(not(target_os = "macos"))]
        let quit_key = KeyBinding::new("ctrl-q", QuitApp, None);
        #[cfg(target_os = "macos")]
        let quit_key = KeyBinding::new("cmd-q", QuitApp, None);
        cx.bind_keys([quit_key, KeyBinding::new("escape", CloseOverlays, None)]);
        cx.on_action(|_: &QuitApp, cx: &mut App| cx.quit());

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
        SPINNER_FRAMES, menu_offset, open_tab_refresh_paths, should_close_menu, spinner_glyph,
    };
    use crate::app::state::{AppState, DiffTab};
    use std::path::PathBuf;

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
        assert!(x <= 1280.0 - 300.0 && y <= 800.0 - 480.0);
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
    fn drop_stash_requires_confirm_and_escape_closes_overlays() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.open_stash_list();
        assert!(!state.arm_drop_stash(0));
        assert_eq!(state.pending_stash_drop, Some(0));
        assert!(state.toast.is_some());
        state.close_overlays_escape();
        assert!(!state.stash_list_open);
        assert_eq!(state.pending_stash_drop, None);
        assert!(state.toast.is_none());
    }

    #[test]
    fn discard_confirmation_arming() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        // Discard-all: first press arms with a persistent prompt.
        assert!(!state.arm_discard_all());
        assert!(state.confirm_discard);
        assert!(state.toast.is_some());
        assert!(state.arm_discard_all());
        assert!(!state.confirm_discard);
        // Per-file: first press arms for that path only.
        assert!(!state.arm_discard_file(PathBuf::from("demo.txt")));
        assert_eq!(state.pending_discard, Some(PathBuf::from("demo.txt")));
        assert!(state.arm_discard_file(PathBuf::from("demo.txt")));
        assert_eq!(state.pending_discard, None);
        // Cancel clears every armed confirmation and the toast.
        assert!(!state.arm_discard_all());
        assert!(!state.arm_discard_file(PathBuf::from("other.txt")));
        state.cancel_discard();
        assert!(!state.confirm_discard);
        assert_eq!(state.pending_discard, None);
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
}
