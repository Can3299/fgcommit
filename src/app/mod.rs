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

use crate::app::diff_view::{DiffViewItem, collapse_diff_lines, gap_count};
use crate::app::state::{DiffTab, HistoricCommitView};
use crate::git::{
    CommitDetails, DiffLine, DiffLineKind, FileStatus, HistoricFile, is_binary_diff,
    is_truncated_diff,
};
use crate::theme;
use crate::widgets::text_area::TextAreaView;
use crate::widgets::text_field::TextFieldView;
use gpui::{
    AnyElement, App, Bounds, Context, Entity, Focusable, KeyBinding, MouseButton, MouseDownEvent,
    Task, TitlebarOptions, Window, WindowBounds, WindowOptions, actions, div, prelude::*, px, size,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

actions!(fgcommit_app, [QuitApp]);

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
/// Error-toast lifetime (confirmations land with Milestone 3 actions).
const ERROR_TOAST_DURATION: Duration = Duration::from_secs(5);
/// Braille spinner frames for the working indicator.
const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Current spinner glyph for the working indicator.
fn spinner_glyph(frame: usize) -> char {
    SPINNER_FRAMES
        .get(frame % SPINNER_FRAMES.len())
        .copied()
        .unwrap_or('⠋')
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
    #[allow(dead_code)]
    needs_content: bool,
}

/// Which open tabs need a background diff refresh after a status load.
///
/// Tabs still loading their first diff are skipped (their in-flight task
/// will finish). A manual refresh reloads every open tab; automatic
/// polls reload only tabs whose on-disk fingerprint changed.
///
/// Milestone 2 adaptation: the master also required loaded file content
/// (and reloaded content for clean tabs) because tabs were inline
/// editors. Read-only tabs have no content yet, so selection keys on the
/// loaded diff alone and refresh is diff-only; `needs_content` keeps the
/// master's clean/dirty meaning for the Milestone 4 editor.
fn open_tab_refresh_paths(state: &AppState) -> Vec<TabRefresh> {
    state
        .tabs
        .iter()
        .filter(|tab| tab.diff_loaded)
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
    /// Whether the Changes statistics card is expanded.
    stats_open: bool,
    /// The 2-second polling loop; held so dropping it cannot cancel it.
    _poll_task: Option<Task<()>>,
}

impl AppView {
    fn new(cx: &mut Context<Self>) -> Self {
        let repo_path = crate::git::default_repo_path();
        log::info!("starting with repository {}", repo_path.display());
        let title_input = cx.new(|cx| TextFieldView::new(cx, "Commit title (required)..."));
        let body_input = cx.new(|cx| TextAreaView::new(cx, "Extended description (optional)..."));
        let mut view = Self {
            state: AppState::new(repo_path),
            title_input,
            body_input,
            stats_open: false,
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
                    let refreshes: Vec<(PathBuf, Option<PathBuf>)> = refresh
                        .into_iter()
                        .map(|tab| (tab.path, tab.old_path))
                        .collect();
                    for (path, old_path) in refreshes {
                        view.load_diff(path, old_path, cx);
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
                let repo_path = self.state.repo_path.clone();
                if let Some(tab_index) = self.state.find_tab(&path.to_path_buf())
                    && let Some(tab) = self.state.tabs.get_mut(tab_index)
                {
                    tab.diff_lines = lines;
                    tab.diff_loaded = true;
                    if tab.is_dirty() {
                        tab.stale_model = true;
                    }
                    // Read-only tabs snapshot the fingerprint here (the
                    // master snapshots on content load) so automatic
                    // polls stay quiet while the file is unchanged.
                    tab.snapshot_disk_state(&repo_path);
                }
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

    /// Open (or activate) the read-only diff tab for a changed file.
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
        // Always (re)validate in the background so external edits cannot
        // leave a stale diff on screen.
        self.load_diff(path, old_path, cx);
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
            // expanded gaps are included in the total.
            let count = gap_count(&tab.diff_lines);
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

    fn on_dismiss_toast(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_toast();
        self.state.confirm_discard = false;
        self.state.pending_discard = None;
        self.state.pending_history_reset = None;
        self.state.pending_stash_drop = None;
        cx.notify();
    }
}

// ---------------------------------------------------------------------------
// Shared little elements
// ---------------------------------------------------------------------------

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
    if tab.stale_model {
        "Diff outdated — reopen the file to refresh.".to_string()
    } else if tab.is_dirty() {
        "Modified — unsaved.".to_string()
    } else if !tab.diff_loaded {
        "Loading diff...".to_string()
    } else if tab.diff_lines.is_empty() {
        "No textual diff for this file.".to_string()
    } else if is_truncated_diff(&tab.diff_lines) {
        "Diff too large — opened read-only to protect the file.".to_string()
    } else if is_binary_diff(&tab.diff_lines) {
        "Binary file — opened read-only.".to_string()
    } else {
        format!("{} diff line(s).", tab.diff_lines.len())
    }
}

impl AppView {
    fn render_commit_panel(&self, _cx: &mut Context<Self>) -> AnyElement {
        let staged = self.state.staged_count();
        let can_commit = self.state.can_commit();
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
                div().flex().flex_row().child(
                    div()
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
                        .child(commit_label),
                ),
            )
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

        let mut header = div()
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
            .child(soft_labeled_button(
                "stage-all",
                "Stage all".to_string(),
                busy || files_empty,
            ))
            .child(soft_labeled_button(
                "unstage-all",
                "Unstage all".to_string(),
                busy || files_empty,
            ))
            .child(refresh_icon_button("refresh-status", busy).on_mouse_down(
                MouseButton::Left,
                cx.listener(Self::on_refresh_status_clicked),
            ));

        if self.stats_open {
            header = header.child(self.render_stats_card());
        }

        let mut column = div().flex().flex_col().gap_1().w_full().child(header);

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
                        .child("+"),
                );
            }
            if file.staged {
                actions = actions.child(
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
                        .child("\u{2212}"),
                );
            }
            actions = actions.child(
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(theme::RADIUS_ICON_BUTTON))
                    .bg(theme::danger_button_color(false, false, busy))
                    .border_1()
                    .border_color(theme::danger_button_border())
                    .text_color(theme::danger_button_text(false, false, busy))
                    .text_size(px(theme::TEXT_SIZE_TITLE))
                    .child("\u{d7}"),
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
                .child(refresh_icon_button("refresh-history", busy).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(Self::on_refresh_history_clicked),
                )),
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
                        .on_mouse_down(
                            MouseButton::Left,
                            entity_handler(entity.clone(), move |view, _ev, _w, cx| {
                                view.history_clicked(oid.clone(), cx);
                            }),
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
                            .child("×"),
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
                            .child("×"),
                    ),
            );
        }
        bar.into_any_element()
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
        let items = collapse_diff_lines(&tab.diff_lines, &tab.expanded_gaps);
        let all_expanded = !items
            .iter()
            .any(|item| matches!(item, DiffViewItem::Gap { .. }));
        let collapsible_gaps = gap_count(&tab.diff_lines);
        let expand_enabled = !self.state.busy && collapsible_gaps > 0;
        let expand_label = if all_expanded {
            "Collapse all"
        } else {
            "Expand all"
        };
        let entity = cx.entity();
        let entity_for_gap = entity.clone();
        let rows = diff_row_elements(&tab.diff_lines, &tab.expanded_gaps, |gap_index| {
            entity_handler(entity_for_gap.clone(), move |view, _ev, _w, cx| {
                view.toggle_diff_gap(tab_index, gap_index, cx);
            })
        });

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
                    ),
            )
            .child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
                    .text_color(theme::text_muted())
                    .child(working_status_text(tab)),
            );

        if !tab.diff_loaded {
            body = body.child(
                div()
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .text_color(theme::text_muted())
                    .child("Loading diff..."),
            );
        }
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
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let working = self.state.working_visible;
        let spinner = spinner_glyph(self.state.spinner_frame);

        let toast_element = match self.state.toast.clone() {
            Some(toast) => {
                let (background, border) = theme::toast_colors(toast.kind);
                div()
                    .flex()
                    .flex_row()
                    .justify_center()
                    .p_2()
                    .child(
                        div()
                            .id("dismiss-toast")
                            .px_4()
                            .py_2()
                            .rounded(px(theme::RADIUS_TOAST))
                            .bg(background)
                            .border_1()
                            .border_color(border)
                            .text_color(theme::text_on_accent())
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_dismiss_toast))
                            .child(toast.text),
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
            .flex()
            .flex_col()
            .size_full()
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
    }
}

/// Build and run the GPUI application.
pub fn run() {
    gpui_platform::application().run(|cx: &mut App| {
        crate::widgets::text_field::init(cx);
        crate::widgets::text_area::init(cx);
        cx.bind_keys([KeyBinding::new("secondary-q", QuitApp, None)]);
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
    use super::{SPINNER_FRAMES, open_tab_refresh_paths, spinner_glyph};
    use crate::app::state::{AppState, DiffTab};
    use std::path::PathBuf;

    fn loaded_tab(repo: &std::path::Path, name: &str) -> DiffTab {
        let mut tab = DiffTab::new(PathBuf::from(name));
        tab.diff_loaded = true;
        tab.base_lines = vec!["one".to_string()];
        tab.snapshot_disk_state(repo);
        tab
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
    fn changed_clean_tab_reloads_diff() {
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
            "clean tab keeps the master clean meaning for Milestone 4"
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
}
