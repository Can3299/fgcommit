//! Elm-style application: `Message`, `update`, `view`, `subscription`.

pub mod state;
pub mod styles;

pub use state::{AppState, DiffTab, HistoricCommitView, HistoryContextMenu, RowKey, ToastKind};

use crate::git::{
    self, ChangesStats, CommitDetails, CommitSummary, DiffLine, FileStatus, StashEntry,
};
use crate::ui::{commit_detail, commit_panel, diff_viewer, file_list, history_panel};
use iced::widget::image::{Handle as ImageHandle, Image};
use iced::widget::text_editor::{
    Action as EditorAction, Cursor as EditorCursor, Edit as EditorEdit, Position as EditorPosition,
};
use iced::widget::{
    MouseArea, Space, button, column, container, row, scrollable, stack, text, text_input,
};
use iced::{Element, Fill, Shrink, Subscription, Task, Theme};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

/// All UI events. Every variant is `Clone + Debug` for the iced runtime.
#[derive(Debug, Clone)]
pub enum Message {
    // Commit panel
    CommitTitleChanged(String),
    CommitBodyEdited(iced::widget::text_editor::Action),
    CommitPressed,
    CommitOptionsToggled,
    CommitOptionsClosed,
    DiscardPressed,
    CancelDiscard,
    // Stash (commit options `>` menus)
    StashPressed,
    StashEditorOpened,
    StashEditorClosed,
    StashMessageChanged(String),
    StashIncludeUntrackedToggled,
    StashConfirmed,
    StashFinished(Result<String, String>),
    PopStashPressed,
    StashListOpened,
    StashListClosed,
    StashListLoaded(Result<Vec<StashEntry>, String>),
    PopStashRequested(usize),
    DropStashRequested(usize),
    StashActionFinished(Result<String, String>),
    // Change list
    FileClicked(usize),
    StageFile(usize),
    UnstageFile(usize),
    DiscardFile(usize),
    StageAll,
    UnstageAll,
    RefreshStatus,
    ChangesStatsHovered,
    // Repository picker
    OpenRepo,
    RepoPicked(Option<PathBuf>),
    // History
    RefreshHistory,
    LoadMoreHistory,
    HistoryCommitClicked(String),
    HistoryFileClicked(PathBuf, Option<PathBuf>),
    HistoryTabSelected(usize),
    HistoryTabClosed(usize),
    BackToWorkingCopy,
    // History context menu (right click on a history row)
    HistoryContextMenuOpened(String),
    HistoryContextMenuClosed,
    CursorMoved(iced::Point),
    HistoryMenuHovered,
    HistoryMenuUnhovered,
    HistoryMenuCloseExpired(u64),
    HistoryBranchNameChanged(String),
    HistoryCopyId(String),
    HistoryCheckoutRequested(String),
    HistoryResetRequested(String),
    HistoryResetConfirmed,
    HistoryRevertRequested(String),
    HistoryBranchRequested(String),
    // Tabs / inline editor
    TabSelected(usize),
    TabClosed(usize),
    ToggleDiffGap(usize, usize),
    ToggleHistoryDiffGap(PathBuf, usize),
    ExpandAllGaps(usize),
    CollapseAllGaps(usize),
    RowAction(
        usize,
        crate::app::state::RowKey,
        iced::widget::text_editor::Action,
    ),
    InlineAddLine(usize, usize),
    RevertTabEdits(usize),
    StageTab(usize),
    UnstageTab(usize),
    DiscardTab(usize),
    SaveTab(usize),
    // Background results
    StatusLoaded(Result<Vec<FileStatus>, String>),
    ChangesStatsLoaded(Result<ChangesStats, String>),
    HistoryLoaded(Result<Vec<CommitSummary>, String>),
    CommitDetailsLoaded(String, Result<CommitDetails, String>),
    HistoryFileDiffLoaded(String, PathBuf, Result<Vec<DiffLine>, String>),
    DiffLoaded(PathBuf, Result<Vec<DiffLine>, String>),
    FileContentLoaded(PathBuf, Result<String, String>),
    StageFinished(FileStatus, Result<(), String>),
    UnstageFinished(FileStatus, Result<(), String>),
    BulkStageFinished(Result<String, String>),
    CommitFinished(Result<String, String>),
    DiscardFinished(Result<(), String>),
    DiscardFileFinished(FileStatus, Result<(), String>),
    HistoryActionFinished(Result<String, String>),
    SaveFinished(PathBuf, String, Result<(), String>),
    // Misc
    Tick,
    SpinnerTick,
    BusyDelayExpired(u64),
    ToastExpired(u64),
    DismissToast,
}

// ---------------------------------------------------------------------------
// Background task helpers (git2 calls run in blocking threads)
// ---------------------------------------------------------------------------

fn status_task(repo_path: PathBuf) -> Task<Message> {
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::load_status(&repo_path)).await {
                Ok(Ok(files)) => Message::StatusLoaded(Ok(files)),
                Ok(Err(err)) => Message::StatusLoaded(Err(format!("{err:#}"))),
                Err(err) => Message::StatusLoaded(Err(format!("status task failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

fn diff_task_for(
    repo_path: PathBuf,
    rel_path: PathBuf,
    old_path: Option<PathBuf>,
) -> Task<Message> {
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || {
                git::load_diff(&repo_path, old_path.as_deref(), &rel_path)
            })
            .await
            {
                Ok(Ok(lines)) => Message::DiffLoaded(msg_path, Ok(lines)),
                Ok(Err(err)) => Message::DiffLoaded(msg_path, Err(format!("{err:#}"))),
                Err(err) => Message::DiffLoaded(msg_path, Err(format!("diff task failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

fn file_content_task(repo_path: PathBuf, rel_path: PathBuf) -> Task<Message> {
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::load_text_content(&repo_path, &rel_path))
                .await
            {
                Ok(Ok(content)) => Message::FileContentLoaded(msg_path, Ok(content)),
                Ok(Err(err)) => Message::FileContentLoaded(msg_path, Err(format!("{err:#}"))),
                Err(err) => {
                    Message::FileContentLoaded(msg_path, Err(format!("load task failed: {err}")))
                }
            }
        },
        |msg| msg,
    )
}

/// One open tab selected for background refresh: the path, its rename origin
/// (when the change list knows one), and whether its workdir content may be
/// reloaded (`false` for dirty tabs, where only the diff refreshes so unsaved
/// edits never shift).
#[derive(Debug, Clone)]
struct TabRefresh {
    path: PathBuf,
    old_path: Option<PathBuf>,
    needs_content: bool,
}

/// Which open tabs need a background refresh after a status load.
///
/// Tabs still loading their first diff/content are skipped (their in-flight
/// tasks will finish). Otherwise a manual refresh reloads every open tab,
/// while automatic polls reload only tabs whose on-disk fingerprint changed,
/// so unchanged tabs keep their expanded gaps and avoid wasted diff work.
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

/// Background diff/content tasks for the tabs selected by
/// [`open_tab_refresh_paths`]. Callers invalidate `diff_cache` entries for
/// these paths first so a concurrent open cannot serve the stale cache.
fn open_tab_refresh_tasks(state: &AppState, refresh: &[TabRefresh]) -> Vec<Task<Message>> {
    let mut tasks = Vec::new();
    for tab in refresh {
        tasks.push(diff_task_for(
            state.repo_path.clone(),
            tab.path.clone(),
            tab.old_path.clone(),
        ));
        if tab.needs_content {
            tasks.push(file_content_task(state.repo_path.clone(), tab.path.clone()));
        }
    }
    tasks
}

/// Load aggregate change statistics in a blocking thread.
///
/// Only spawned when the Changes info button is hovered, so idle polls and
/// renders never pay for line counting.
fn changes_stats_task(repo_path: PathBuf) -> Task<Message> {
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::compute_changes_stats(&repo_path)).await
            {
                Ok(Ok(stats)) => Message::ChangesStatsLoaded(Ok(stats)),
                Ok(Err(err)) => Message::ChangesStatsLoaded(Err(format!("{err:#}"))),
                Err(err) => Message::ChangesStatsLoaded(Err(format!("stats failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

fn stage_task(repo_path: PathBuf, file: FileStatus) -> Task<Message> {
    let msg_file = file.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::stage_status(&repo_path, &file)).await {
                Ok(Ok(())) => Message::StageFinished(msg_file, Ok(())),
                Ok(Err(err)) => Message::StageFinished(msg_file, Err(format!("{err:#}"))),
                Err(err) => Message::StageFinished(msg_file, Err(format!("stage failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

fn unstage_task(repo_path: PathBuf, file: FileStatus) -> Task<Message> {
    let msg_file = file.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::unstage_status(&repo_path, &file)).await
            {
                Ok(Ok(())) => Message::UnstageFinished(msg_file, Ok(())),
                Ok(Err(err)) => Message::UnstageFinished(msg_file, Err(format!("{err:#}"))),
                Err(err) => {
                    Message::UnstageFinished(msg_file, Err(format!("unstage failed: {err}")))
                }
            }
        },
        |msg| msg,
    )
}

/// Whether a row cursor sits at the very start without a selection, i.e. a
/// Backspace must merge the row upward instead of deleting a character.
fn cursor_at_start(state: &AppState, tab_index: usize, key: RowKey) -> bool {
    state
        .tabs
        .get(tab_index)
        .and_then(|tab| tab.row_contents.get(&key))
        .is_some_and(|content| {
            let cursor = content.cursor();
            cursor.position.line == 0 && cursor.position.column == 0 && cursor.selection.is_none()
        })
}

/// Whether a row cursor sits at the very end without a selection, i.e. a
/// Delete must merge the next row downward instead of deleting a character.
///
/// The end check is conservative (`>=`): cursor columns of exotic text may
/// lag behind the char count, in which case Delete safely does nothing.
fn cursor_at_end(state: &AppState, tab_index: usize, key: RowKey) -> bool {
    state
        .tabs
        .get(tab_index)
        .and_then(|tab| tab.row_contents.get(&key))
        .is_some_and(|content| {
            let cursor = content.cursor();
            let len = content.line(0).map_or(0, |line| line.text.chars().count());
            cursor.position.line == 0 && cursor.selection.is_none() && cursor.position.column >= len
        })
}

/// Drop a row absorbed by a neighbor (its text was merged elsewhere).
fn remove_row(tab: &mut DiffTab, key: RowKey) {
    match key {
        RowKey::Base(idx) => tab.absorb_base(idx),
        RowKey::Extra { anchor, id } => tab.remove_extra(anchor, id),
    }
}

/// Move every line after the first of a row editor into new inserted rows.
///
/// Keeps the single-line invariant after Enter (performed by the caller so
/// the break happens at the real cursor) and after multi-line pastes. When
/// `focus_new`, focus moves to the first created row.
fn break_row(
    state: &mut AppState,
    tab_index: usize,
    key: RowKey,
    focus_new: bool,
) -> Task<Message> {
    let parts: Vec<String> = match state
        .tabs
        .get(tab_index)
        .and_then(|tab| tab.row_contents.get(&key))
    {
        Some(content) => content.lines().map(|line| line.text.into_owned()).collect(),
        None => return Task::none(),
    };
    let Some((first, rest)) = parts.split_first() else {
        return Task::none();
    };
    if rest.is_empty() {
        if let Some(tab) = state.tabs.get_mut(tab_index) {
            tab.sync_row(key);
        }
        return Task::none();
    }
    let inserted_total: usize = match state.tabs.get(tab_index) {
        Some(tab) => tab.inserted_before.values().map(Vec::len).sum(),
        None => return Task::none(),
    };
    if inserted_total.saturating_add(rest.len()) > crate::git::diff::MAX_DIFF_LINES {
        // Roll the break back so the editor matches the model.
        if let Some(tab) = state.tabs.get_mut(tab_index) {
            tab.build_contents();
        }
        return show_error(state, "Too many inserted lines.".to_string());
    }
    let Some(tab) = state.tabs.get_mut(tab_index) else {
        return Task::none();
    };
    tab.set_row_text(key, first);
    tab.sync_row(key);
    let (anchor, start_pos) = match key {
        RowKey::Base(idx) => (idx.saturating_add(1).min(tab.base_lines.len()), 0),
        RowKey::Extra { anchor, id } => {
            let pos = tab.inserted_before.get(&anchor).map_or(0, |extras| {
                extras
                    .iter()
                    .position(|e| e.id == id)
                    .map_or(extras.len(), |i| i.saturating_add(1))
            });
            (anchor, pos)
        }
    };
    let mut first_id = None;
    for (offset, line) in rest.iter().enumerate() {
        let id = tab.insert_extra_at(anchor, start_pos.saturating_add(offset), line.clone());
        if first_id.is_none() {
            first_id = Some(id);
        }
    }
    match (focus_new, first_id) {
        (true, Some(id)) => iced::widget::operation::focus(diff_viewer::row_widget_id(
            tab_index,
            RowKey::Extra { anchor, id },
        )),
        _ => Task::none(),
    }
}

/// Backspace at a row start: merge the row into the previous visible row.
///
/// The current text is appended to its neighbor, so nothing typed is lost;
/// an empty line simply vanishes, like in a normal text editor.
fn merge_up(state: &mut AppState, tab_index: usize, key: RowKey) -> Task<Message> {
    let current = match state.tabs.get(tab_index) {
        Some(tab) => tab.row_text(key),
        None => return Task::none(),
    };
    let prev = state.tabs.get(tab_index).and_then(|tab| tab.prev_key(key));
    let Some(prev_key) = prev else {
        // First row: only an empty row can go away.
        if current.is_empty()
            && let Some(tab) = state.tabs.get_mut(tab_index)
        {
            remove_row(tab, key);
        }
        return Task::none();
    };
    let Some(tab) = state.tabs.get_mut(tab_index) else {
        return Task::none();
    };
    let prev_text = tab.row_text(prev_key);
    let junction = prev_text.chars().count();
    let combined = format!("{prev_text}{current}");
    if let Some(content) = tab.row_contents.get_mut(&prev_key) {
        *content = iced::widget::text_editor::Content::with_text(&combined);
        content.move_to(EditorCursor {
            position: EditorPosition {
                line: 0,
                column: junction,
            },
            selection: None,
        });
    }
    remove_row(tab, key);
    tab.sync_row(prev_key);
    iced::widget::operation::focus(diff_viewer::row_widget_id(tab_index, prev_key))
}

/// Delete at a row end: merge the next visible row into the current one.
fn merge_down(state: &mut AppState, tab_index: usize, key: RowKey) -> Task<Message> {
    let next = state.tabs.get(tab_index).and_then(|tab| tab.next_key(key));
    let Some(next_key) = next else {
        return Task::none();
    };
    let Some(tab) = state.tabs.get_mut(tab_index) else {
        return Task::none();
    };
    let current = tab.row_text(key);
    let junction = current.chars().count();
    let following = tab.row_text(next_key);
    let combined = format!("{current}{following}");
    if let Some(content) = tab.row_contents.get_mut(&key) {
        *content = iced::widget::text_editor::Content::with_text(&combined);
        content.move_to(EditorCursor {
            position: EditorPosition {
                line: 0,
                column: junction,
            },
            selection: None,
        });
    }
    remove_row(tab, next_key);
    tab.sync_row(key);
    Task::none()
}

fn discard_file_task(repo_path: PathBuf, file: FileStatus) -> Task<Message> {
    let msg_file = file.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::discard_status(&repo_path, &file)).await
            {
                Ok(Ok(())) => Message::DiscardFileFinished(msg_file, Ok(())),
                Ok(Err(err)) => Message::DiscardFileFinished(msg_file, Err(format!("{err:#}"))),
                Err(err) => {
                    Message::DiscardFileFinished(msg_file, Err(format!("discard failed: {err}")))
                }
            }
        },
        |msg| msg,
    )
}

/// Load commit history (newest first, bounded by `limit`).
fn history_task(repo_path: PathBuf, limit: usize) -> Task<Message> {
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::load_history(&repo_path, limit)).await {
                Ok(Ok(commits)) => Message::HistoryLoaded(Ok(commits)),
                Ok(Err(err)) => Message::HistoryLoaded(Err(format!("{err:#}"))),
                Err(err) => Message::HistoryLoaded(Err(format!("history failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

/// Load one commit's summary + changed files.
fn commit_details_task(repo_path: PathBuf, oid: String) -> Task<Message> {
    let msg_oid = oid.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::load_commit_details(&repo_path, &oid))
                .await
            {
                Ok(Ok(details)) => Message::CommitDetailsLoaded(msg_oid, Ok(details)),
                Ok(Err(err)) => Message::CommitDetailsLoaded(msg_oid, Err(format!("{err:#}"))),
                Err(err) => {
                    Message::CommitDetailsLoaded(msg_oid, Err(format!("commit load failed: {err}")))
                }
            }
        },
        |msg| msg,
    )
}

/// Load one file's diff inside a historic commit.
fn history_file_diff_task(
    repo_path: PathBuf,
    oid: String,
    old_path: Option<PathBuf>,
    rel_path: PathBuf,
) -> Task<Message> {
    let msg_oid = oid.clone();
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || {
                git::load_commit_file_diff(&repo_path, &oid, old_path.as_deref(), &rel_path)
            })
            .await
            {
                Ok(Ok(lines)) => Message::HistoryFileDiffLoaded(msg_oid, msg_path, Ok(lines)),
                Ok(Err(err)) => {
                    Message::HistoryFileDiffLoaded(msg_oid, msg_path, Err(format!("{err:#}")))
                }
                Err(err) => Message::HistoryFileDiffLoaded(
                    msg_oid,
                    msg_path,
                    Err(format!("diff load failed: {err}")),
                ),
            }
        },
        |msg| msg,
    )
}

/// Run a history context-menu git operation in a blocking thread.
fn history_action_task(
    action: impl FnOnce() -> anyhow::Result<String> + Send + 'static,
) -> Task<Message> {
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(action).await {
                Ok(Ok(info)) => Message::HistoryActionFinished(Ok(info)),
                Ok(Err(err)) => Message::HistoryActionFinished(Err(format!("{err:#}"))),
                Err(err) => {
                    Message::HistoryActionFinished(Err(format!("history action failed: {err}")))
                }
            }
        },
        |msg| msg,
    )
}

fn checkout_task(repo_path: PathBuf, oid: String) -> Task<Message> {
    history_action_task(move || git::checkout_commit(&repo_path, &oid))
}

fn reset_task(repo_path: PathBuf, oid: String) -> Task<Message> {
    history_action_task(move || git::reset_hard_to_commit(&repo_path, &oid))
}

fn revert_task(repo_path: PathBuf, oid: String) -> Task<Message> {
    history_action_task(move || git::revert_commit(&repo_path, &oid))
}

fn branch_task(repo_path: PathBuf, name: String, oid: String) -> Task<Message> {
    history_action_task(move || git::create_branch_at_commit(&repo_path, &name, &oid))
}

/// Stash current changes in a blocking thread.
///
/// `message` is `None` for the git-standard generated WIP message.
fn stash_push_task(
    repo_path: PathBuf,
    message: Option<String>,
    include_untracked: bool,
) -> Task<Message> {
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || {
                git::stash_push(&repo_path, message.as_deref(), include_untracked)
            })
            .await
            {
                Ok(Ok(info)) => Message::StashFinished(Ok(info)),
                Ok(Err(err)) => Message::StashFinished(Err(format!("{err:#}"))),
                Err(err) => Message::StashFinished(Err(format!("stash failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

/// Load the stash list in a blocking thread.
fn stash_list_task(repo_path: PathBuf) -> Task<Message> {
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::list_stashes(&repo_path)).await {
                Ok(Ok(entries)) => Message::StashListLoaded(Ok(entries)),
                Ok(Err(err)) => Message::StashListLoaded(Err(format!("{err:#}"))),
                Err(err) => Message::StashListLoaded(Err(format!("stash list failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

/// Pop or drop one stash entry in a blocking thread.
fn stash_entry_task(repo_path: PathBuf, index: usize, drop: bool) -> Task<Message> {
    Task::perform(
        async move {
            let outcome = tokio::task::spawn_blocking(move || {
                if drop {
                    git::drop_stash(&repo_path, index)
                } else {
                    git::pop_stash(&repo_path, index)
                }
            })
            .await;
            match outcome {
                Ok(Ok(info)) => Message::StashActionFinished(Ok(info)),
                Ok(Err(err)) => Message::StashActionFinished(Err(format!("{err:#}"))),
                Err(err) => {
                    Message::StashActionFinished(Err(format!("stash action failed: {err}")))
                }
            }
        },
        |msg| msg,
    )
}

/// How long success and guidance toasts stay visible.
const INFO_TOAST_DURATION: Duration = Duration::from_secs(3);
/// How long error toasts stay visible.
const ERROR_TOAST_DURATION: Duration = Duration::from_secs(5);

/// Schedule automatic dismissal of the toast identified by `seq`.
fn toast_task(seq: u64, duration: Duration) -> Task<Message> {
    Task::perform(
        async move {
            tokio::time::sleep(duration).await;
            Message::ToastExpired(seq)
        },
        |msg| msg,
    )
}

/// Show a completed-operation toast that disappears on its own.
fn show_success(state: &mut AppState, text: String) -> Task<Message> {
    let seq = state.set_toast(text, ToastKind::Success);
    toast_task(seq, INFO_TOAST_DURATION)
}

/// Show a guidance toast that disappears on its own.
fn show_info(state: &mut AppState, text: String) -> Task<Message> {
    let seq = state.set_toast(text, ToastKind::Info);
    toast_task(seq, INFO_TOAST_DURATION)
}

/// Show an error toast that disappears on its own.
fn show_error(state: &mut AppState, text: String) -> Task<Message> {
    log::warn!("toast error: {text}");
    let seq = state.set_toast(text, ToastKind::Error);
    toast_task(seq, ERROR_TOAST_DURATION)
}

/// Show a confirmation prompt that stays until dismissed or acted upon.
fn show_persistent_info(state: &mut AppState, text: String) {
    state.set_toast(text, ToastKind::Info);
}

/// Delay before the working indicator appears. Fast operations finish
/// silently; only longer ones show the bottom popup.
const WORKING_DELAY: Duration = Duration::from_millis(500);
/// Animation interval of the working indicator spinner.
const SPINNER_INTERVAL: Duration = Duration::from_millis(120);
/// Braille spinner frames for the working indicator popup.
const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Current spinner glyph for the working indicator.
fn spinner_glyph(frame: usize) -> char {
    SPINNER_FRAMES
        .get(frame % SPINNER_FRAMES.len())
        .copied()
        .unwrap_or('⠋')
}

/// Schedule the delayed working indicator for the busy operation `seq`.
fn busy_delay_task(seq: u64) -> Task<Message> {
    Task::perform(
        async move {
            tokio::time::sleep(WORKING_DELAY).await;
            Message::BusyDelayExpired(seq)
        },
        |msg| msg,
    )
}

/// Mark a background operation as busy and schedule its delayed indicator.
fn begin_busy(state: &mut AppState) -> Task<Message> {
    let seq = state.mark_busy();
    busy_delay_task(seq)
}

/// Delay after the cursor leaves the context menu before it closes.
/// Re-entering the menu cancels the pending close.
const MENU_HOVER_CLOSE_DELAY: Duration = Duration::from_millis(1000);

/// Schedule closing the context menu unless the cursor re-enters it first.
fn menu_close_task(seq: u64) -> Task<Message> {
    Task::perform(
        async move {
            tokio::time::sleep(MENU_HOVER_CLOSE_DELAY).await;
            Message::HistoryMenuCloseExpired(seq)
        },
        |msg| msg,
    )
}

/// Whether a delayed menu-close timer may close the menu now.
///
/// Stale timers (superseded by a newer hover enter/leave) never close, and a
/// re-hovered menu stays open.
fn should_close_menu(timer_seq: u64, current_seq: u64, hovered: bool) -> bool {
    timer_seq == current_seq && !hovered
}

/// Clamp a cursor position to a menu offset that stays on screen.
///
/// Keeps a small margin from the top-left corner and leaves room for the
/// menu card at the right/bottom edges. History rows live in the left pane,
/// so the right clamp rarely triggers in practice.
fn menu_offset(position: iced::Point) -> (f32, f32) {
    const MENU_WIDTH: f32 = 300.0;
    const MENU_HEIGHT: f32 = 480.0;
    const MARGIN: f32 = 8.0;
    const MAX_X: f32 = 1280.0;
    const MAX_Y: f32 = 800.0;
    let x = (position.x + 4.0)
        .max(MARGIN)
        .min((MAX_X - MENU_WIDTH).max(MARGIN));
    let y = (position.y + 4.0)
        .max(MARGIN)
        .min((MAX_Y - MENU_HEIGHT).max(MARGIN));
    (x, y)
}

// ---------------------------------------------------------------------------
// Boot / update / view / subscription
// ---------------------------------------------------------------------------

/// Initial state + first status and history load.
pub fn boot() -> (AppState, Task<Message>) {
    let repo_path = git::default_repo_path();
    log::info!("starting with repository {}", repo_path.display());
    let state = AppState::new(repo_path.clone());
    (
        state,
        Task::batch(vec![
            Task::done(Message::RefreshStatus),
            history_task(repo_path, crate::git::history::INITIAL_HISTORY_LIMIT),
        ]),
    )
}

pub fn update(state: &mut AppState, message: Message) -> Task<Message> {
    match message {
        Message::CommitTitleChanged(title) => {
            state.commit_title = title;
            Task::none()
        }
        Message::CommitBodyEdited(action) => {
            state.commit_body.perform(action);
            Task::none()
        }
        Message::CommitOptionsToggled => {
            state.commit_options_open = !state.commit_options_open;
            Task::none()
        }
        Message::CommitOptionsClosed => {
            state.commit_options_open = false;
            Task::none()
        }
        Message::CommitPressed => {
            state.show_working_copy();
            state.pending_discard = None;
            if !state.can_commit() {
                return show_error(
                    state,
                    "Add a commit title and stage at least one file.".to_string(),
                );
            }
            state.clear_toast();
            let busy_delay = begin_busy(state);
            let repo = state.repo_path.clone();
            let title = state.commit_title.clone();
            let body = state.commit_body.text();
            Task::batch(vec![
                busy_delay,
                Task::perform(
                    async move {
                        match tokio::task::spawn_blocking(move || {
                            git::create_commit(&repo, &title, &body)
                        })
                        .await
                        {
                            Ok(Ok(id)) => Message::CommitFinished(Ok(id)),
                            Ok(Err(err)) => Message::CommitFinished(Err(format!("{err:#}"))),
                            Err(err) => {
                                Message::CommitFinished(Err(format!("commit failed: {err}")))
                            }
                        }
                    },
                    |msg| msg,
                ),
            ])
        }
        Message::CommitFinished(result) => {
            state.clear_busy();
            match result {
                Ok(id) => {
                    let short: String = id.chars().take(8).collect();
                    log::info!("commit created: {id}");
                    state.commit_title.clear();
                    state.commit_body = iced::widget::text_editor::Content::new();
                    state.diff_cache.clear();
                    state.tabs.clear();
                    state.active_tab = None;
                    state.show_working_copy();
                    state.commit_options_open = false;
                    let expiry = show_success(state, format!("Committed {short}"));
                    Task::batch(vec![
                        status_task(state.repo_path.clone()),
                        history_task(state.repo_path.clone(), state.history_limit),
                        expiry,
                    ])
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::DiscardPressed => {
            if !state.confirm_discard {
                state.confirm_discard = true;
                show_persistent_info(
                    state,
                    "Press Discard again to confirm, or Cancel.".to_string(),
                );
                return Task::none();
            }
            state.confirm_discard = false;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            let repo = state.repo_path.clone();
            Task::batch(vec![
                busy_delay,
                Task::perform(
                    async move {
                        match tokio::task::spawn_blocking(move || git::discard_all_changes(&repo))
                            .await
                        {
                            Ok(Ok(())) => Message::DiscardFinished(Ok(())),
                            Ok(Err(err)) => Message::DiscardFinished(Err(format!("{err:#}"))),
                            Err(err) => {
                                Message::DiscardFinished(Err(format!("discard failed: {err}")))
                            }
                        }
                    },
                    |msg| msg,
                ),
            ])
        }
        Message::CancelDiscard => {
            state.confirm_discard = false;
            state.pending_discard = None;
            state.pending_history_reset = None;
            state.pending_stash_drop = None;
            state.clear_toast();
            Task::none()
        }
        Message::DiscardFinished(result) => {
            state.clear_busy();
            state.pending_discard = None;
            match result {
                Ok(()) => {
                    log::warn!("all changes discarded in {}", state.repo_path.display());
                    state.diff_cache.clear();
                    state.commit_options_open = false;
                    let expiry = show_success(state, "All changes discarded.".to_string());
                    Task::batch(vec![status_task(state.repo_path.clone()), expiry])
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::StashPressed => {
            if state.busy {
                return Task::none();
            }
            state.show_working_copy();
            state.pending_discard = None;
            state.commit_options_open = false;
            state.stash_editor_open = false;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                stash_push_task(state.repo_path.clone(), None, state.stash_include_untracked),
            ])
        }
        Message::StashEditorOpened => {
            state.commit_options_open = false;
            state.stash_editor_open = true;
            state.pending_stash_drop = None;
            Task::none()
        }
        Message::StashEditorClosed => {
            state.stash_editor_open = false;
            Task::none()
        }
        Message::StashMessageChanged(message) => {
            state.stash_message = message;
            Task::none()
        }
        Message::StashIncludeUntrackedToggled => {
            state.stash_include_untracked = !state.stash_include_untracked;
            Task::none()
        }
        Message::StashConfirmed => {
            if state.busy {
                return Task::none();
            }
            state.show_working_copy();
            state.pending_discard = None;
            state.commit_options_open = false;
            state.clear_toast();
            let message = if state.stash_message.trim().is_empty() {
                None
            } else {
                Some(state.stash_message.clone())
            };
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                stash_push_task(
                    state.repo_path.clone(),
                    message,
                    state.stash_include_untracked,
                ),
            ])
        }
        Message::StashFinished(result) => {
            state.clear_busy();
            match result {
                Ok(info) => {
                    log::info!("stash: {info}");
                    state.diff_cache.clear();
                    state.commit_options_open = false;
                    state.stash_editor_open = false;
                    state.stash_message.clear();
                    let expiry = show_success(state, info);
                    let mut tasks = vec![status_task(state.repo_path.clone()), expiry];
                    if state.stash_list_open {
                        state.stash_list_loading = true;
                        tasks.push(stash_list_task(state.repo_path.clone()));
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::PopStashPressed => {
            if state.busy {
                return Task::none();
            }
            state.show_working_copy();
            state.pending_discard = None;
            state.commit_options_open = false;
            state.stash_list_open = false;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                stash_entry_task(state.repo_path.clone(), 0, false),
            ])
        }
        Message::StashListOpened => {
            state.commit_options_open = false;
            state.stash_list_open = true;
            state.stash_list_loading = true;
            state.pending_stash_drop = None;
            state.clear_toast();
            stash_list_task(state.repo_path.clone())
        }
        Message::StashListClosed => {
            state.stash_list_open = false;
            state.stash_list_loading = false;
            state.pending_stash_drop = None;
            state.clear_toast();
            Task::none()
        }
        Message::StashListLoaded(result) => {
            state.stash_list_loading = false;
            match result {
                Ok(entries) => {
                    state.stash_list = entries;
                    Task::none()
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::PopStashRequested(index) => {
            if state.busy {
                return Task::none();
            }
            state.show_working_copy();
            state.pending_discard = None;
            state.pending_stash_drop = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                stash_entry_task(state.repo_path.clone(), index, false),
            ])
        }
        Message::DropStashRequested(index) => {
            if state.busy {
                return Task::none();
            }
            let armed = state.pending_stash_drop == Some(index);
            if !armed {
                state.pending_stash_drop = Some(index);
                show_persistent_info(
                    state,
                    format!("Click Drop again to permanently delete stash #{index}."),
                );
                return Task::none();
            }
            state.pending_stash_drop = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                stash_entry_task(state.repo_path.clone(), index, true),
            ])
        }
        Message::StashActionFinished(result) => {
            state.clear_busy();
            state.pending_stash_drop = None;
            match result {
                Ok(info) => {
                    log::info!("stash action: {info}");
                    state.diff_cache.clear();
                    state.commit_options_open = false;
                    let expiry = show_success(state, info);
                    let mut tasks = vec![status_task(state.repo_path.clone()), expiry];
                    if state.stash_list_open {
                        state.stash_list_loading = true;
                        tasks.push(stash_list_task(state.repo_path.clone()));
                    } else {
                        state.stash_list_open = false;
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::FileClicked(index) => {
            // Working-copy interaction always returns to the working-copy
            // pane when a historic commit is open.
            state.show_working_copy();
            let file = match state.files.get(index) {
                Some(file) => file.clone(),
                None => return Task::none(),
            };
            let path = file.path.clone();
            let old_path = file.old_path().map(|path| path.to_path_buf());
            if let Some(tab_index) = state.find_tab(&path) {
                state.active_tab = Some(tab_index);
                return Task::none();
            }
            // Serve from cache when available, but still revalidate in
            // background so an external edit cannot leave a stale diff on
            // screen. The content task below snapshots the disk fingerprint
            // on arrival, which keeps later polls quiet when unchanged.
            let mut tab = DiffTab::new(path.clone());
            let mut tasks = Vec::new();
            match state.diff_cache.get(&path) {
                Some(cached) => {
                    tab.diff_lines = cached.clone();
                    tab.diff_loaded = true;
                    tasks.push(diff_task_for(
                        state.repo_path.clone(),
                        path.clone(),
                        old_path.clone(),
                    ));
                }
                None => {
                    tasks.push(diff_task_for(
                        state.repo_path.clone(),
                        path.clone(),
                        old_path.clone(),
                    ));
                }
            }
            tasks.push(file_content_task(state.repo_path.clone(), path));
            state.tabs.push(tab);
            state.active_tab = Some(state.tabs.len().saturating_sub(1));
            Task::batch(tasks)
        }
        Message::StageFile(index) => {
            state.show_working_copy();
            state.pending_discard = None;
            let file = match state.files.get(index) {
                Some(file) => file.clone(),
                None => return Task::none(),
            };
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![busy_delay, stage_task(state.repo_path.clone(), file)])
        }
        Message::UnstageFile(index) => {
            state.show_working_copy();
            state.pending_discard = None;
            let file = match state.files.get(index) {
                Some(file) => file.clone(),
                None => return Task::none(),
            };
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                unstage_task(state.repo_path.clone(), file),
            ])
        }
        Message::DiscardFile(index) => {
            state.show_working_copy();
            let file = match state.files.get(index) {
                Some(file) => file.clone(),
                None => return Task::none(),
            };
            let path = file.path.clone();
            let armed = match state.pending_discard.as_ref() {
                Some(pending) => pending == &path,
                None => false,
            };
            if !armed {
                state.pending_discard = Some(path.clone());
                show_persistent_info(
                    state,
                    format!(
                        "Press discard again to confirm discarding {}.",
                        path.display()
                    ),
                );
                return Task::none();
            }
            state.pending_discard = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                discard_file_task(state.repo_path.clone(), file),
            ])
        }
        Message::DiscardFileFinished(file, result) => {
            state.clear_busy();
            state.pending_discard = None;
            let path = file.path.clone();
            match result {
                Ok(()) => {
                    state.diff_cache.remove(&path);
                    if let Some(tab) = state.find_tab(&path).and_then(|i| state.tabs.get_mut(i)) {
                        // The workdir content changed on disk; drop staged
                        // edits so the reload below rebuilds a clean model.
                        tab.clear_edits();
                    }
                    log::warn!(
                        "discarded {} in {}",
                        path.display(),
                        state.repo_path.display()
                    );
                    let expiry = show_success(state, format!("Discarded {}.", path.display()));
                    let mut tasks = vec![status_task(state.repo_path.clone()), expiry];
                    if state.find_tab(&path).is_some() {
                        tasks.push(diff_task_for(
                            state.repo_path.clone(),
                            path.clone(),
                            file.old_path().map(|path| path.to_path_buf()),
                        ));
                        tasks.push(file_content_task(state.repo_path.clone(), path));
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::StageAll => {
            state.show_working_copy();
            state.pending_discard = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            let repo = state.repo_path.clone();
            let files = state.files.clone();
            Task::batch(vec![
                busy_delay,
                Task::perform(
                    async move {
                        let outcome = tokio::task::spawn_blocking(move || {
                            git::stage::stage_all(&repo, &files)
                        })
                        .await;
                        match outcome {
                            Ok(Ok(n)) => {
                                Message::BulkStageFinished(Ok(format!("Staged {n} file(s).")))
                            }
                            Ok(Err(err)) => Message::BulkStageFinished(Err(format!("{err:#}"))),
                            Err(err) => {
                                Message::BulkStageFinished(Err(format!("stage all failed: {err}")))
                            }
                        }
                    },
                    |msg| msg,
                ),
            ])
        }
        Message::UnstageAll => {
            state.show_working_copy();
            state.pending_discard = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            let repo = state.repo_path.clone();
            let files = state.files.clone();
            Task::batch(vec![
                busy_delay,
                Task::perform(
                    async move {
                        let outcome = tokio::task::spawn_blocking(move || {
                            git::stage::unstage_all(&repo, &files)
                        })
                        .await;
                        match outcome {
                            Ok(Ok(n)) => {
                                Message::BulkStageFinished(Ok(format!("Unstaged {n} file(s).")))
                            }
                            Ok(Err(err)) => Message::BulkStageFinished(Err(format!("{err:#}"))),
                            Err(err) => Message::BulkStageFinished(Err(format!(
                                "unstage all failed: {err}"
                            ))),
                        }
                    },
                    |msg| msg,
                ),
            ])
        }
        Message::StageFinished(file, result) | Message::UnstageFinished(file, result) => {
            state.clear_busy();
            let path = file.path.clone();
            match result {
                Ok(()) => {
                    state.diff_cache.remove(&path);
                    let mut tasks = vec![status_task(state.repo_path.clone())];
                    if state.find_tab(&path).is_some() {
                        tasks.push(diff_task_for(
                            state.repo_path.clone(),
                            path,
                            file.old_path().map(|path| path.to_path_buf()),
                        ));
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::BulkStageFinished(result) => {
            state.clear_busy();
            match result {
                Ok(info) => {
                    state.diff_cache.clear();
                    let expiry = show_success(state, info);
                    let mut tasks = vec![status_task(state.repo_path.clone()), expiry];
                    for tab in &state.tabs {
                        let old_path = state
                            .files
                            .iter()
                            .find(|file| file.path == tab.path)
                            .and_then(|file| file.old_path())
                            .map(|path| path.to_path_buf());
                        tasks.push(diff_task_for(
                            state.repo_path.clone(),
                            tab.path.clone(),
                            old_path,
                        ));
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::RefreshStatus => {
            state.clear_toast();
            // Force open tabs to reload even when their on-disk fingerprint
            // looks unchanged; consumed by the next `StatusLoaded`.
            state.force_tab_refresh = true;
            let busy_delay = begin_busy(state);
            Task::batch(vec![busy_delay, status_task(state.repo_path.clone())])
        }
        Message::ChangesStatsHovered => {
            // Stale-while-revalidate: keep showing the cached summary while
            // a fresh computation runs, so the tooltip never flickers.
            if state.changes_stats_loading {
                return Task::none();
            }
            state.changes_stats_loading = true;
            changes_stats_task(state.repo_path.clone())
        }
        Message::ChangesStatsLoaded(result) => {
            state.changes_stats_loading = false;
            match result {
                Ok(stats) => {
                    state.changes_stats = Some(stats);
                    state.changes_stats_error = None;
                }
                Err(err) => {
                    state.changes_stats_error = Some(err);
                }
            }
            Task::none()
        }
        Message::RefreshHistory => {
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                history_task(state.repo_path.clone(), state.history_limit),
            ])
        }
        Message::LoadMoreHistory => {
            state.history_limit = state
                .history_limit
                .saturating_add(crate::git::history::HISTORY_PAGE_SIZE);
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                history_task(state.repo_path.clone(), state.history_limit),
            ])
        }
        Message::HistoryLoaded(result) => {
            state.clear_busy();
            match result {
                Ok(commits) => {
                    state.history = commits;
                    Task::none()
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::HistoryCommitClicked(oid) => {
            // Reuse an already open tab when possible.
            if let Some(index) = state.find_history_tab(&oid) {
                state.active_history_tab = Some(index);
                return Task::none();
            }
            if let Some(cached) = state.history_cache.get(&oid) {
                let view = HistoricCommitView {
                    details: cached.details.clone(),
                    open_file: cached.open_file.clone(),
                    file_diffs: cached.file_diffs.clone(),
                    loading_diff: false,
                    expanded_gaps: cached.expanded_gaps.clone(),
                };
                state.history_tabs.push(view);
                state.active_history_tab = Some(state.history_tabs.len().saturating_sub(1));
                return Task::none();
            }
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                commit_details_task(state.repo_path.clone(), oid),
            ])
        }
        Message::CommitDetailsLoaded(oid, result) => {
            state.clear_busy();
            match result {
                Ok(details) => {
                    if state.history_cache.len() >= crate::git::MAX_HISTORY_CACHE {
                        state.history_cache.clear();
                    }
                    state
                        .history_cache
                        .insert(oid.clone(), HistoricCommitView::new(details.clone()));
                    // A second click may have opened the tab while loading.
                    if let Some(index) = state.find_history_tab(&oid) {
                        state.active_history_tab = Some(index);
                    } else {
                        state.history_tabs.push(HistoricCommitView::new(details));
                        state.active_history_tab = Some(state.history_tabs.len().saturating_sub(1));
                    }
                    Task::none()
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::HistoryFileClicked(path, old_path) => {
            let oid = match state.active_history() {
                Some(selected) => selected.oid().to_string(),
                None => return Task::none(),
            };
            let cached = state
                .active_history()
                .and_then(|selected| selected.file_diffs.get(&path))
                .is_some();
            if let Some(selected) = state.active_history_mut() {
                selected.open_file = Some(path.clone());
                selected.loading_diff = !cached;
            }
            if cached {
                Task::none()
            } else {
                history_file_diff_task(state.repo_path.clone(), oid, old_path, path)
            }
        }
        Message::HistoryFileDiffLoaded(oid, path, result) => {
            let tab_index = match state.find_history_tab(&oid) {
                Some(index) => index,
                None => return Task::none(),
            };
            match result {
                Ok(lines) => {
                    if let Some(tab) = state.history_tabs.get_mut(tab_index) {
                        tab.file_diffs.insert(path.clone(), lines);
                        tab.loading_diff = false;
                        tab.expanded_gaps.remove(&path);
                    }
                    // Refresh the cache entry as well.
                    if let Some(cached) = state.history_cache.get_mut(&oid)
                        && let Some(tab) = state.history_tabs.get(tab_index)
                    {
                        cached.file_diffs = tab.file_diffs.clone();
                        cached.open_file = tab.open_file.clone();
                        cached.expanded_gaps = tab.expanded_gaps.clone();
                    }
                    Task::none()
                }
                Err(err) => {
                    if let Some(tab) = state.history_tabs.get_mut(tab_index) {
                        tab.loading_diff = false;
                    }
                    show_error(state, format!("diff failed: {err}"))
                }
            }
        }
        Message::HistoryTabSelected(index) => {
            if index < state.history_tabs.len() {
                state.active_history_tab = Some(index);
            }
            Task::none()
        }
        Message::HistoryTabClosed(index) => {
            state.close_history_tab(index);
            Task::none()
        }
        Message::BackToWorkingCopy => {
            state.show_working_copy();
            Task::none()
        }
        Message::HistoryContextMenuOpened(oid) => {
            let position = state.last_cursor.unwrap_or(iced::Point::ORIGIN);
            state.history_context_menu = Some(HistoryContextMenu { oid, position });
            state.menu_hovered = false;
            // Invalidate any pending delayed-close timer.
            state.menu_close_seq = state.menu_close_seq.wrapping_add(1);
            state.pending_history_reset = None;
            Task::none()
        }
        Message::HistoryContextMenuClosed => {
            state.history_context_menu = None;
            state.menu_hovered = false;
            // Invalidate any pending delayed-close timer.
            state.menu_close_seq = state.menu_close_seq.wrapping_add(1);
            state.pending_history_reset = None;
            state.new_branch_name.clear();
            state.stash_editor_open = false;
            state.stash_list_open = false;
            state.stash_list_loading = false;
            state.pending_stash_drop = None;
            state.clear_toast();
            Task::none()
        }
        Message::CursorMoved(point) => {
            state.last_cursor = Some(point);
            Task::none()
        }
        Message::HistoryMenuHovered => {
            state.menu_hovered = true;
            // Cancel the pending delayed close, if any.
            state.menu_close_seq = state.menu_close_seq.wrapping_add(1);
            Task::none()
        }
        Message::HistoryMenuUnhovered => {
            state.menu_hovered = false;
            state.menu_close_seq = state.menu_close_seq.wrapping_add(1);
            menu_close_task(state.menu_close_seq)
        }
        Message::HistoryMenuCloseExpired(seq) => {
            if state.history_context_menu.is_some()
                && should_close_menu(seq, state.menu_close_seq, state.menu_hovered)
            {
                state.history_context_menu = None;
                state.pending_history_reset = None;
                state.new_branch_name.clear();
                state.clear_toast();
            }
            Task::none()
        }
        Message::HistoryBranchNameChanged(name) => {
            state.new_branch_name = name;
            Task::none()
        }
        Message::HistoryCopyId(oid) => {
            state.history_context_menu = None;
            state.pending_history_reset = None;
            let short: String = oid.chars().take(8).collect();
            let expiry = show_success(state, format!("Commit {short} copied."));
            Task::batch(vec![iced::clipboard::write::<Message>(oid), expiry])
        }
        Message::HistoryCheckoutRequested(oid) => {
            state.history_context_menu = None;
            state.pending_history_reset = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                checkout_task(state.repo_path.clone(), oid),
            ])
        }
        Message::HistoryResetRequested(oid) => {
            state.pending_history_reset = Some(oid.clone());
            let short: String = oid.chars().take(8).collect();
            show_persistent_info(
                state,
                format!(
                    "Reset current branch to {short}? Press Reset again to confirm, or Cancel."
                ),
            );
            Task::none()
        }
        Message::HistoryResetConfirmed => {
            let oid = match state.pending_history_reset.clone() {
                Some(oid) => oid,
                None => return Task::none(),
            };
            state.pending_history_reset = None;
            state.history_context_menu = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![busy_delay, reset_task(state.repo_path.clone(), oid)])
        }
        Message::HistoryRevertRequested(oid) => {
            state.history_context_menu = None;
            state.pending_history_reset = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![busy_delay, revert_task(state.repo_path.clone(), oid)])
        }
        Message::HistoryBranchRequested(oid) => {
            let name = state.new_branch_name.trim().to_string();
            if name.is_empty() {
                return show_error(state, "Enter a branch name first.".to_string());
            }
            state.new_branch_name.clear();
            state.history_context_menu = None;
            state.pending_history_reset = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                branch_task(state.repo_path.clone(), name, oid),
            ])
        }
        Message::HistoryActionFinished(result) => {
            state.clear_busy();
            state.pending_history_reset = None;
            match result {
                Ok(info) => {
                    log::info!("history action: {info}");
                    state.history_context_menu = None;
                    state.new_branch_name.clear();
                    state.diff_cache.clear();
                    let expiry = show_success(state, info);
                    Task::batch(vec![
                        status_task(state.repo_path.clone()),
                        history_task(state.repo_path.clone(), state.history_limit),
                        expiry,
                    ])
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::StatusLoaded(result) => {
            state.clear_busy();
            match result {
                Ok(files) => {
                    if files != state.files {
                        state.invalidate_changes_stats();
                    }
                    state.files = files;
                    state.prune_cache();
                    state.prune_tabs();
                    // Drop a stale per-file discard confirmation when the
                    // file vanished from the change list.
                    if let Some(pending) = state.pending_discard.as_ref()
                        && !state.files.iter().any(|f| &f.path == pending)
                    {
                        state.pending_discard = None;
                    }
                    // Reload open tabs whose workdir file changed externally
                    // (or every tab after a manual refresh). Dirty tabs get a
                    // diff-only refresh so the model is marked stale without
                    // moving anchors under unsaved edits. Manual refresh sets
                    // `force_tab_refresh`; automatic polls rely on the
                    // on-disk fingerprint so unchanged tabs keep their gaps.
                    let refresh = open_tab_refresh_paths(state);
                    state.force_tab_refresh = false;
                    for tab in &refresh {
                        state.diff_cache.remove(&tab.path);
                    }
                    let tasks = open_tab_refresh_tasks(state, &refresh);
                    Task::batch(tasks)
                }
                Err(err) => {
                    state.force_tab_refresh = false;
                    show_error(state, err)
                }
            }
        }
        Message::DiffLoaded(path, result) => {
            match result {
                Ok(lines) => {
                    state.diff_cache.insert(path.clone(), lines.clone());
                    if let Some(tab_index) = state.find_tab(&path)
                        && let Some(tab) = state.tabs.get_mut(tab_index)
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
                }
                Err(err) => {
                    // Only surface the error when the tab is still open.
                    let tab_open = state.find_tab(&path).is_some();
                    if let Some(tab_index) = state.find_tab(&path)
                        && let Some(tab) = state.tabs.get_mut(tab_index)
                    {
                        tab.diff_loaded = true;
                    }
                    if tab_open {
                        return show_error(state, format!("diff failed: {err}"));
                    }
                }
            }
            Task::none()
        }
        Message::FileContentLoaded(path, result) => {
            // Path-based lookup: tab indexes may have shifted while loading.
            let tab_index = state.find_tab(&path);
            match result {
                Ok(content) => {
                    if let Some(tab) = tab_index.and_then(|i| state.tabs.get_mut(i)) {
                        if tab.is_dirty() {
                            // A load queued while clean raced unsaved edits:
                            // keep the editing base and flag the model stale
                            // instead of shifting anchors under the user.
                            if tab.diff_loaded {
                                tab.stale_model = true;
                            }
                        } else {
                            let (lines, final_newline) = git::split_content_lines(&content);
                            tab.base_lines = lines;
                            tab.final_newline = final_newline;
                            tab.content_loaded = true;
                            tab.content_error = None;
                            tab.snapshot_disk_state(&state.repo_path);
                            if tab.diff_loaded {
                                tab.rebuild_model();
                            }
                        }
                    }
                }
                Err(err) => {
                    // Expected read-only cases (binary, too large, unreadable)
                    // are already explained by the tab status line, so keep
                    // them out of the global error banner. Dirty tabs keep
                    // their editing base; only flag staleness.
                    if let Some(tab) = tab_index.and_then(|i| state.tabs.get_mut(i)) {
                        if tab.is_dirty() {
                            if tab.diff_loaded {
                                tab.stale_model = true;
                            }
                        } else {
                            tab.content_loaded = true;
                            tab.content_error = Some(err);
                            tab.snapshot_disk_state(&state.repo_path);
                        }
                    }
                }
            }
            Task::none()
        }
        Message::ToggleDiffGap(tab_index, gap_index) => {
            if let Some(tab) = state.tabs.get_mut(tab_index)
                && !tab.expanded_gaps.remove(&gap_index)
            {
                tab.expanded_gaps.insert(gap_index);
            }
            Task::none()
        }
        Message::ToggleHistoryDiffGap(path, gap_index) => {
            let oid = match state.active_history() {
                Some(selected) => selected.oid().to_string(),
                None => return Task::none(),
            };
            if let Some(selected) = state.active_history_mut() {
                let entry = selected.expanded_gaps.entry(path.clone()).or_default();
                if !entry.remove(&gap_index) {
                    entry.insert(gap_index);
                }
            }
            if let Some(selected) = state.active_history() {
                let gaps = selected.expanded_gaps.clone();
                if let Some(cached) = state.history_cache.get_mut(&oid) {
                    cached.expanded_gaps = gaps;
                }
            }
            Task::none()
        }
        Message::RowAction(tab_index, key, action) => {
            // Freeze editing while a background task runs so a save snapshot
            // cannot race in-flight keystrokes.
            if state.busy {
                return Task::none();
            }
            let editable = state
                .tabs
                .get(tab_index)
                .is_some_and(|tab| tab.can_edit_inline() && tab.row_contents.contains_key(&key));
            if !editable {
                return Task::none();
            }
            match action {
                EditorAction::Edit(EditorEdit::Enter) => {
                    if let Some(tab) = state.tabs.get_mut(tab_index)
                        && let Some(content) = tab.row_contents.get_mut(&key)
                    {
                        // Let the editor break the line at the real cursor,
                        // then move the trailing part into a new row below.
                        content.perform(EditorAction::Edit(EditorEdit::Enter));
                    }
                    break_row(state, tab_index, key, true)
                }
                EditorAction::Edit(EditorEdit::Backspace)
                    if cursor_at_start(state, tab_index, key) =>
                {
                    merge_up(state, tab_index, key)
                }
                EditorAction::Edit(EditorEdit::Delete) if cursor_at_end(state, tab_index, key) => {
                    merge_down(state, tab_index, key)
                }
                other => {
                    if let Some(tab) = state.tabs.get_mut(tab_index)
                        && let Some(content) = tab.row_contents.get_mut(&key)
                    {
                        content.perform(other);
                    }
                    // Pastes may introduce line breaks; normalize them into rows.
                    break_row(state, tab_index, key, false)
                }
            }
        }
        Message::InlineAddLine(tab_index, anchor) => {
            if state.busy {
                return Task::none();
            }
            let (editable, clamped, inserted_total) = match state.tabs.get(tab_index) {
                Some(tab) => (
                    tab.can_edit_inline(),
                    anchor.min(tab.base_lines.len()),
                    tab.inserted_before.values().map(Vec::len).sum::<usize>(),
                ),
                None => return Task::none(),
            };
            if !editable {
                return Task::none();
            }
            if inserted_total >= crate::git::diff::MAX_DIFF_LINES {
                return show_error(state, "Too many inserted lines.".to_string());
            }
            let Some(tab) = state.tabs.get_mut(tab_index) else {
                return Task::none();
            };
            let pos = tab.inserted_before.get(&clamped).map_or(0, Vec::len);
            let id = tab.insert_extra_at(clamped, pos, String::new());
            iced::widget::operation::focus(crate::ui::diff_viewer::row_widget_id(
                tab_index,
                crate::app::state::RowKey::Extra {
                    anchor: clamped,
                    id,
                },
            ))
        }
        Message::RevertTabEdits(tab_index) => {
            let reverted = state.tabs.get_mut(tab_index).is_some_and(|tab| {
                tab.clear_edits();
                true
            });
            if reverted {
                show_success(state, "Inline edits reverted.".to_string())
            } else {
                Task::none()
            }
        }
        Message::ExpandAllGaps(tab_index) => {
            if let Some(tab) = state.tabs.get_mut(tab_index) {
                // Count gaps against a fully collapsed layout so already
                // expanded gaps are included in the total.
                tab.expanded_gaps.clear();
                let count = crate::ui::diff_viewer::build_inline_items(tab)
                    .iter()
                    .filter(|i| matches!(i, crate::ui::diff_viewer::InlineItem::Gap { .. }))
                    .count();
                tab.expanded_gaps = (0..count).collect();
            }
            Task::none()
        }
        Message::CollapseAllGaps(tab_index) => {
            if let Some(tab) = state.tabs.get_mut(tab_index) {
                tab.expanded_gaps.clear();
            }
            Task::none()
        }
        Message::StageTab(tab_index) => {
            let path = match state.tabs.get(tab_index) {
                Some(tab) => tab.path.clone(),
                None => return Task::none(),
            };
            let file = match state.files.iter().find(|file| file.path == path) {
                Some(file) => file.clone(),
                None => return Task::none(),
            };
            if state.tabs.get(tab_index).is_some_and(|t| t.is_dirty()) {
                return show_info(state, "Save changes before staging.".to_string());
            }
            state.show_working_copy();
            state.pending_discard = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![busy_delay, stage_task(state.repo_path.clone(), file)])
        }
        Message::UnstageTab(tab_index) => {
            let path = match state.tabs.get(tab_index) {
                Some(tab) => tab.path.clone(),
                None => return Task::none(),
            };
            let file = match state.files.iter().find(|file| file.path == path) {
                Some(file) => file.clone(),
                None => return Task::none(),
            };
            state.show_working_copy();
            state.pending_discard = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                unstage_task(state.repo_path.clone(), file),
            ])
        }
        Message::DiscardTab(tab_index) => {
            state.show_working_copy();
            let path = match state.tabs.get(tab_index) {
                Some(tab) => tab.path.clone(),
                None => return Task::none(),
            };
            let file = match state.files.iter().find(|file| file.path == path) {
                Some(file) => file.clone(),
                None => return Task::none(),
            };
            let armed = state.pending_discard.as_ref().is_some_and(|p| p == &path);
            if !armed {
                state.pending_discard = Some(path.clone());
                show_persistent_info(
                    state,
                    format!(
                        "Press discard again to confirm discarding {}.",
                        path.display()
                    ),
                );
                return Task::none();
            }
            state.pending_discard = None;
            state.clear_toast();
            let busy_delay = begin_busy(state);
            Task::batch(vec![
                busy_delay,
                discard_file_task(state.repo_path.clone(), file),
            ])
        }
        Message::SaveTab(tab_index) => {
            let content = match state.tabs.get(tab_index) {
                Some(tab) if tab.can_edit_inline() && tab.is_dirty() => {
                    let inserted: std::collections::HashMap<usize, Vec<String>> = tab
                        .inserted_before
                        .iter()
                        .map(|(anchor, extras)| {
                            (*anchor, extras.iter().map(|e| e.text.clone()).collect())
                        })
                        .collect();
                    git::render_inline_save(
                        &tab.base_lines,
                        &tab.line_overrides,
                        &tab.deleted_lines,
                        &inserted,
                        tab.final_newline,
                    )
                }
                _ => return Task::none(),
            };
            let path = match state.tabs.get(tab_index) {
                Some(tab) => tab.path.clone(),
                None => return Task::none(),
            };
            state.clear_toast();
            let busy_delay = begin_busy(state);
            let repo = state.repo_path.clone();
            let msg_path = path.clone();
            let saved = content.clone();
            Task::batch(vec![
                busy_delay,
                Task::perform(
                    async move {
                        let outcome = tokio::task::spawn_blocking(move || {
                            git::save_file_content(&repo, &path, &content)
                        })
                        .await;
                        match outcome {
                            Ok(Ok(())) => Message::SaveFinished(msg_path, saved, Ok(())),
                            Ok(Err(err)) => Message::SaveFinished(
                                msg_path,
                                String::new(),
                                Err(format!("{err:#}")),
                            ),
                            Err(err) => Message::SaveFinished(
                                msg_path,
                                String::new(),
                                Err(format!("save failed: {err}")),
                            ),
                        }
                    },
                    |msg| msg,
                ),
            ])
        }
        Message::SaveFinished(path, saved, result) => {
            state.clear_busy();
            match result {
                Ok(()) => {
                    let tab_open = state.find_tab(&path).is_some();
                    if let Some(tab) = state.find_tab(&path).and_then(|i| state.tabs.get_mut(i)) {
                        let (lines, final_newline) = git::split_content_lines(&saved);
                        tab.base_lines = lines;
                        tab.final_newline = final_newline;
                        tab.clear_edits();
                        tab.snapshot_disk_state(&state.repo_path);
                    }
                    state.diff_cache.remove(&path);
                    let old_path = state
                        .files
                        .iter()
                        .find(|file| file.path == path)
                        .and_then(|file| file.old_path())
                        .map(|old| old.to_path_buf());
                    let mut tasks = vec![
                        diff_task_for(state.repo_path.clone(), path.clone(), old_path),
                        status_task(state.repo_path.clone()),
                    ];
                    if tab_open {
                        tasks.push(show_success(state, "File saved.".to_string()));
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::OpenRepo => Task::perform(
            async move {
                let picked = match tokio::task::spawn_blocking(|| {
                    rfd::FileDialog::new()
                        .set_title("Open git repository")
                        .pick_folder()
                })
                .await
                {
                    Ok(selection) => selection,
                    Err(err) => {
                        log::error!("folder picker task failed: {err}");
                        None
                    }
                };
                Message::RepoPicked(picked)
            },
            |msg| msg,
        ),
        Message::RepoPicked(picked) => {
            let folder = match picked {
                Some(p) => p,
                None => return Task::none(),
            };
            match git::discover_repo(&folder) {
                Ok(workdir) => {
                    log::info!("switching repository to {}", workdir.display());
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
                    let busy_delay = begin_busy(state);
                    Task::batch(vec![
                        busy_delay,
                        status_task(state.repo_path.clone()),
                        history_task(state.repo_path.clone(), state.history_limit),
                    ])
                }
                Err(err) => show_error(state, format!("{err:#}")),
            }
        }
        Message::TabSelected(index) => {
            if index < state.tabs.len() {
                state.show_working_copy();
                state.active_tab = Some(index);
            }
            Task::none()
        }
        Message::TabClosed(index) => {
            if index < state.tabs.len() {
                state.tabs.remove(index);
                state.active_tab = match state.active_tab {
                    Some(active) if active == index => {
                        if state.tabs.is_empty() {
                            None
                        } else {
                            Some(index.min(state.tabs.len().saturating_sub(1)))
                        }
                    }
                    Some(active) if active > index => Some(active.saturating_sub(1)),
                    other => other,
                };
            }
            Task::none()
        }
        Message::Tick => {
            // Silent polling refresh: never mark busy so buttons don't flicker.
            if state.busy {
                Task::none()
            } else {
                status_task(state.repo_path.clone())
            }
        }
        Message::SpinnerTick => {
            if state.working_visible {
                state.advance_spinner();
            }
            Task::none()
        }
        Message::BusyDelayExpired(seq) => {
            state.show_working_if_current(seq);
            Task::none()
        }
        Message::ToastExpired(seq) => {
            state.dismiss_expired(seq);
            Task::none()
        }
        Message::DismissToast => {
            state.clear_toast();
            state.confirm_discard = false;
            state.pending_discard = None;
            state.pending_history_reset = None;
            state.pending_stash_drop = None;
            Task::none()
        }
    }
}

/// Poll the repository every 2 seconds (cheap `git status`, no `notify`),
/// animate the working indicator while visible, and listen for `Esc` to
/// dismiss the history context menu.
pub fn subscription(state: &AppState) -> Subscription<Message> {
    let mut subscriptions = vec![
        iced::time::every(Duration::from_secs(2)).map(|_| Message::Tick),
        iced::event::listen_with(history_event_mapper),
    ];
    if state.working_visible {
        subscriptions.push(iced::time::every(SPINNER_INTERVAL).map(|_| Message::SpinnerTick));
    }
    Subscription::batch(subscriptions)
}

/// Map global events to messages: `Esc` dismisses the context menu.
///
/// Cursor tracking intentionally does not go through here (every mouse move
/// would re-render); history rows report their own cursor position instead.
fn history_event_mapper(
    event: iced::Event,
    _status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    match event {
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            ..
        }) => Some(Message::HistoryContextMenuClosed),
        _ => None,
    }
}

pub fn theme(_state: &AppState) -> Theme {
    Theme::Dark
}

/// Display size of the header logo. Large enough to read at a glance,
/// small enough to keep the top bar compact.
const LOGO_SIZE: f32 = 28.0;

/// Cached header logo handle.
///
/// The image handle carries a unique id, so building it once and cloning
/// keeps the decoded image cached instead of re-decoding on every view.
/// It reuses the embedded window icon bytes, so no extra asset is bundled.
fn logo_handle() -> ImageHandle {
    static LOGO_HANDLE: OnceLock<ImageHandle> = OnceLock::new();
    LOGO_HANDLE
        .get_or_init(|| ImageHandle::from_bytes(WINDOW_ICON_PNG))
        .clone()
}

/// Top repository bar: current path, open-folder and refresh actions.
///
/// The application logo sits at the far left so the header carries the
/// product identity without any extra text next to it.
fn repo_bar(state: &AppState) -> Element<'_, Message> {
    let logo = Image::new(logo_handle()).width(LOGO_SIZE).height(LOGO_SIZE);
    let path = text(state.repo_path.to_string_lossy().into_owned())
        .size(13)
        .color(styles::text_primary());
    let open = button(text("Open repo...").size(12))
        .style(styles::soft_button)
        .on_press(Message::OpenRepo)
        .padding([6, 12]);
    let bar = row![
        logo,
        text("Repo:").size(13).color(styles::text_muted()),
        path,
        Space::new().width(Fill),
        open,
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);
    container(bar)
        .padding([10, 14])
        .width(Fill)
        .style(styles::card)
        .into()
}

/// Floating toast notification near the bottom edge, Android-style.
///
/// Transient toasts disappear on their own; discard confirmations stay until
/// the user confirms, cancels or dismisses them.
fn toast_overlay(state: &AppState) -> Option<Element<'_, Message>> {
    let toast = state.toast.as_ref()?;
    let kind = toast.kind;
    let actions = if state.confirm_discard
        || state.pending_discard.is_some()
        || state.pending_history_reset.is_some()
    {
        row![
            button(text("Cancel").size(12))
                .on_press(Message::CancelDiscard)
                .padding([4, 10]),
            button(text("Dismiss").size(12))
                .on_press(Message::DismissToast)
                .padding([4, 10]),
        ]
        .spacing(3)
    } else {
        row![
            button(text("Dismiss").size(12))
                .on_press(Message::DismissToast)
                .padding([4, 10])
        ]
    };
    let pill = container(
        row![text(toast.text.clone()).size(13), actions]
            .spacing(6)
            .align_y(iced::Alignment::Center),
    )
    .padding([10, 18])
    .width(Shrink)
    .style(move |theme| styles::toast_container(theme, kind));
    Some(
        container(pill)
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Bottom)
            .padding(iced::Padding {
                bottom: 28.0,
                ..iced::Padding::new(0.0)
            })
            .into(),
    )
}

/// Delayed working indicator near the bottom edge, styled like a toast.
///
/// Only shown when a background operation outlasts `WORKING_DELAY`, so fast
/// operations never flash it. The braille spinner animates via `SpinnerTick`.
fn working_overlay(state: &AppState) -> Option<Element<'_, Message>> {
    if !state.working_visible {
        return None;
    }
    let glyph = spinner_glyph(state.spinner_frame);
    let pill = container(
        row![
            text(glyph.to_string()).size(14).color(styles::accent()),
            text("Working...").size(13).color(styles::text_primary()),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
    )
    .padding([10, 18])
    .width(Shrink)
    .style(|theme| styles::toast_container(theme, ToastKind::Info));
    // Sit above the toast when both are visible so they never overlap.
    let bottom = if state.toast.is_some() { 76.0 } else { 28.0 };
    Some(
        container(pill)
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Bottom)
            .padding(iced::Padding {
                bottom,
                ..iced::Padding::new(0.0)
            })
            .into(),
    )
}

/// Unified tab bar of the right pane: working-copy file tabs and open
/// historic commits side by side, like a single tab strip.
fn right_tab_bar(state: &AppState) -> Element<'_, Message> {
    if state.tabs.is_empty() && state.history_tabs.is_empty() {
        return container(row![]).padding(0).into();
    }
    let mut bar = row![].spacing(3);
    for (index, tab) in state.tabs.iter().enumerate() {
        let is_active = state.active_history_tab.is_none() && Some(index) == state.active_tab;
        let label = if is_active {
            format!("● {}", tab.title())
        } else {
            tab.title()
        };
        let tab_style = if is_active {
            styles::tab_active
        } else {
            styles::tab_inactive
        };
        let select = button(text(label).size(12))
            .style(tab_style)
            .on_press(Message::TabSelected(index))
            .padding([6, 12]);
        let close = button(text("×").size(13))
            .style(styles::close_button)
            .on_press(Message::TabClosed(index))
            .padding([6, 9]);
        bar = bar.push(
            container(row![select, close].spacing(1))
                .padding(0)
                .style(styles::row_card),
        );
    }
    for (index, tab) in state.history_tabs.iter().enumerate() {
        let is_active = Some(index) == state.active_history_tab;
        let title = tab.tab_title();
        let label = if is_active {
            format!("● {title}")
        } else {
            title
        };
        let tab_style = if is_active {
            styles::tab_active
        } else {
            styles::tab_inactive
        };
        let select = button(text(label).size(12))
            .style(tab_style)
            .on_press(Message::HistoryTabSelected(index))
            .padding([6, 12]);
        let close = button(text("×").size(13))
            .style(styles::close_button)
            .on_press(Message::HistoryTabClosed(index))
            .padding([6, 9]);
        bar = bar.push(
            container(row![select, close].spacing(1))
                .padding(0)
                .style(styles::row_card),
        );
    }
    scrollable(bar)
        .direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::new()
                .width(8)
                .margin(2)
                .scroller_width(6),
        ))
        .style(styles::scrollable_style)
        .into()
}

/// Context menu for the right-clicked history commit, placed next to the mouse.
///
/// iced has no native popup menu, so the menu renders above the content
/// (same `stack` pattern as the toast). A transparent backdrop closes the
/// menu when the empty area is clicked; leaving the menu starts a short
/// timer that re-hovering cancels, and `Esc` closes it too. There is
/// deliberately no close button.
fn history_context_overlay(state: &AppState) -> Option<Element<'_, Message>> {
    let menu = state.history_context_menu.clone()?;
    let oid = menu.oid;
    let summary = state.history.iter().find(|c| c.id == oid);
    let short = summary.map_or("????????".to_string(), |c| c.short_id.clone());
    let title: String = summary
        .map_or("Unknown commit".to_string(), |c| c.title.clone())
        .chars()
        .take(40)
        .collect();
    let meta = summary.map_or(String::new(), |c| c.author.clone());
    let reset_armed = state.pending_history_reset.as_ref() == Some(&oid);

    let badge = container(text(short).size(11))
        .padding([3, 6])
        .style(styles::accent_badge);
    let header = column![
        text("COMMIT ACTIONS").size(10).color(styles::text_muted()),
        row![
            badge,
            column![
                text(title).size(13).color(styles::text_primary()),
                text(meta).size(11).color(styles::text_muted()),
            ]
            .spacing(1),
        ]
        .spacing(6)
        .align_y(iced::Alignment::Center),
    ]
    .spacing(4);

    let divider = || {
        container(column![])
            .width(Fill)
            .height(1)
            .style(styles::menu_divider)
    };

    let copy = button(text("Copy commit ID").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!state.busy).then_some(Message::HistoryCopyId(oid.clone())))
        .padding([6, 12])
        .width(Fill);
    let checkout = button(text("Check out this commit").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!state.busy).then_some(Message::HistoryCheckoutRequested(oid.clone())))
        .padding([6, 12])
        .width(Fill);
    let revert = button(text("Revert this commit").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!state.busy).then_some(Message::HistoryRevertRequested(oid.clone())))
        .padding([6, 12])
        .width(Fill);
    let branch_input = text_input("New branch name...", &state.new_branch_name)
        .on_input(Message::HistoryBranchNameChanged)
        .padding(6)
        .style(styles::rounded_input);
    let branch = button(text("Create branch here").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!state.busy).then_some(Message::HistoryBranchRequested(oid.clone())))
        .padding([6, 12])
        .width(Fill);
    let reset_label = if reset_armed {
        "Confirm reset --hard to here"
    } else {
        "Reset current branch here (--hard)"
    };
    let reset = button(text(reset_label).size(13))
        .style(styles::danger_button)
        .on_press_maybe(if state.busy {
            None
        } else if reset_armed {
            Some(Message::HistoryResetConfirmed)
        } else {
            Some(Message::HistoryResetRequested(oid.clone()))
        })
        .padding([6, 12])
        .width(Fill);

    let card = container(
        column![
            header,
            divider(),
            copy,
            checkout,
            revert,
            divider(),
            text("CREATE BRANCH").size(10).color(styles::text_muted()),
            branch_input,
            branch,
            divider(),
            text("DANGER ZONE").size(10).color(styles::text_muted()),
            reset,
        ]
        .spacing(6)
        .width(Fill),
    )
    .padding(10)
    .width(iced::Length::Fixed(300.0))
    .style(styles::context_menu);

    let hovered = MouseArea::new(card)
        .on_enter(Message::HistoryMenuHovered)
        .on_exit(Message::HistoryMenuUnhovered);

    // Transparent backdrop: clicks on the empty area dismiss the menu.
    // Menu items sit above it, so their clicks never reach the backdrop.
    let backdrop = MouseArea::new(container(column![]).width(Fill).height(Fill))
        .on_press(Message::HistoryContextMenuClosed)
        .on_right_press(Message::HistoryContextMenuClosed);

    let (offset_x, offset_y) = menu_offset(menu.position);
    let placed = container(hovered)
        .width(Fill)
        .height(Fill)
        .padding(iced::Padding {
            top: offset_y,
            right: 0.0,
            bottom: 0.0,
            left: offset_x,
        })
        .align_x(iced::alignment::Horizontal::Left)
        .align_y(iced::alignment::Vertical::Top);

    Some(stack![backdrop, placed].width(Fill).height(Fill).into())
}

/// Stash message editor opened via the `>` button next to `Stash changes`.
///
/// Centered modal in the same style as the history context menu. The message
/// is optional: an empty input falls back to the git-standard WIP message.
fn stash_editor_overlay(state: &AppState) -> Option<Element<'_, Message>> {
    if !state.stash_editor_open {
        return None;
    }
    let backdrop = MouseArea::new(container(column![]).width(Fill).height(Fill))
        .on_press(Message::StashEditorClosed)
        .on_right_press(Message::StashEditorClosed);
    let message_input = text_input("Message (optional)...", &state.stash_message)
        .on_input(Message::StashMessageChanged)
        .padding(8)
        .style(styles::rounded_input);
    let untracked_label = if state.stash_include_untracked {
        "☑ Include untracked files"
    } else {
        "☐ Include untracked files"
    };
    let untracked = button(text(untracked_label).size(13))
        .style(styles::soft_button)
        .on_press_maybe((!state.busy).then_some(Message::StashIncludeUntrackedToggled))
        .padding([6, 12])
        .width(Fill);
    let cancel = button(text("Cancel").size(13))
        .style(styles::soft_button)
        .on_press(Message::StashEditorClosed)
        .padding([6, 12])
        .width(Fill);
    let confirm = button(text("Stash changes").size(13))
        .style(styles::primary_button)
        .on_press_maybe((!state.busy).then_some(Message::StashConfirmed))
        .padding([6, 12])
        .width(Fill);
    let card = container(
        column![
            text("STASH CHANGES").size(10).color(styles::text_muted()),
            text("Temporarily save your changes.")
                .size(13)
                .color(styles::text_primary()),
            message_input,
            untracked,
            row![cancel, confirm].spacing(6),
        ]
        .spacing(8)
        .width(Fill),
    )
    .padding(12)
    .width(iced::Length::Fixed(360.0))
    .style(styles::context_menu);
    let centered = container(card)
        .width(Fill)
        .height(Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center);
    Some(stack![backdrop, centered].width(Fill).height(Fill).into())
}

/// Stash list opened via the `>` button next to `Pop stash`.
///
/// Centered modal with one row per saved stash and Pop/Drop actions.
fn stash_list_overlay(state: &AppState) -> Option<Element<'_, Message>> {
    if !state.stash_list_open {
        return None;
    }
    let backdrop = MouseArea::new(container(column![]).width(Fill).height(Fill))
        .on_press(Message::StashListClosed)
        .on_right_press(Message::StashListClosed);
    let divider = || {
        container(column![])
            .width(Fill)
            .height(1)
            .style(styles::menu_divider)
    };
    let mut entries = column![].spacing(6);
    for entry in &state.stash_list {
        let badge = container(text(format!("#{}", entry.index)).size(12))
            .padding([3, 6])
            .style(styles::accent_badge);
        let label = text(entry.message.clone())
            .size(13)
            .color(styles::text_primary());
        let pop = button(text("Pop").size(13))
            .style(styles::soft_button)
            .on_press_maybe((!state.busy).then_some(Message::PopStashRequested(entry.index)))
            .padding([6, 12]);
        let drop_label = if state.pending_stash_drop == Some(entry.index) {
            "Confirm drop"
        } else {
            "Drop"
        };
        let drop = button(text(drop_label).size(13))
            .style(styles::danger_button)
            .on_press_maybe((!state.busy).then_some(Message::DropStashRequested(entry.index)))
            .padding([6, 12]);
        let entry_row = container(
            column![
                row![badge, label]
                    .spacing(6)
                    .align_y(iced::Alignment::Center),
                row![pop, drop].spacing(6),
            ]
            .spacing(6),
        )
        .padding(8)
        .width(Fill)
        .style(styles::row_card);
        entries = entries.push(entry_row);
    }
    if !state.stash_list_loading && state.stash_list.is_empty() {
        entries = entries.push(
            text("No saved stashes yet.")
                .size(13)
                .color(styles::text_muted()),
        );
    }
    let list: Element<'_, Message> = scrollable(entries).height(280).into();
    let refresh = button(text("Refresh").size(13))
        .style(styles::soft_button)
        .on_press_maybe((!state.busy).then_some(Message::StashListOpened))
        .padding([6, 12])
        .width(Fill);
    let close = button(text("Close").size(13))
        .style(styles::soft_button)
        .on_press(Message::StashListClosed)
        .padding([6, 12])
        .width(Fill);
    let show_hint = state.stash_list_loading || !state.stash_list.is_empty();
    let mut card_col = column![text("STASH LIST").size(10).color(styles::text_muted()),];
    if show_hint {
        card_col = card_col.push(
            text("Pop restores a stash. Drop deletes it permanently.")
                .size(13)
                .color(styles::text_muted()),
        );
    }
    let card = container(
        card_col
            .push(divider())
            .push(list)
            .push(divider())
            .push(row![refresh, close].spacing(6))
            .spacing(8)
            .width(Fill),
    )
    .padding(12)
    .width(iced::Length::Fixed(420.0))
    .style(styles::context_menu);
    let centered = container(card)
        .width(Fill)
        .height(Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center);
    Some(stack![backdrop, centered].width(Fill).height(Fill).into())
}

pub fn view(state: &AppState) -> Element<'_, Message> {
    // Shared layout metrics so the left and right panes stay symmetric:
    // equal outer padding, equal gap between panes and equal gaps between
    // stacked sections.
    const OUTER_PADDING: f32 = 6.0;
    const PANE_GAP: f32 = 6.0;
    const SECTION_GAP: f32 = 6.0;
    const SCROLL_GAP: f32 = 4.0;
    const LEFT_PANE_WIDTH: f32 = 400.0;

    let mut page = column![repo_bar(state)].spacing(PANE_GAP);

    // The whole left column scrolls as one page: commit panel, Changes
    // and History stay reachable together without nested scroll areas.
    // The scrollbar is embedded (takes layout space beside the cards with
    // a gap) instead of floating over them, so card corner radii on the
    // right edge stay fully visible and the left pane mirrors the right.
    let left = container(
        scrollable(
            column![
                commit_panel::view(state),
                file_list::view(state),
                history_panel::view(state),
            ]
            .spacing(SECTION_GAP)
            .width(Fill),
        )
        .direction(scrollable::Direction::Vertical(
            scrollable::Scrollbar::new()
                .width(10)
                .margin(1)
                .scroller_width(6),
        ))
        .spacing(SCROLL_GAP)
        .style(styles::scrollable_style)
        .id("left-pane")
        .height(Fill)
        .width(Fill),
    )
    .width(LEFT_PANE_WIDTH)
    .height(Fill);

    let body: Element<'_, Message> = match state
        .active_history_tab
        .and_then(|i| state.history_tabs.get(i))
    {
        Some(selected) => commit_detail::view(selected, state.busy),
        None => diff_viewer::working_body(
            &state.tabs,
            state.active_tab,
            &state.files,
            state.busy,
            state.pending_discard.as_deref(),
        ),
    };

    let right: Element<'_, Message> = container(column![right_tab_bar(state), body].spacing(6))
        .width(Fill)
        .height(Fill)
        .into();

    page = page.push(row![left, right].spacing(PANE_GAP).height(Fill));

    let base: Element<'_, Message> = container(page)
        .padding(OUTER_PADDING)
        .width(Fill)
        .height(Fill)
        .into();
    // Always render both overlay layers (empty when hidden) so opening or
    // closing an overlay never reshapes the widget tree: reshaping moves the
    // left pane's scrollable, which resets its scroll offset and makes the
    // menu appear offset from the mouse.
    let toast_layer: Element<'_, Message> = match toast_overlay(state) {
        Some(overlay) => overlay,
        None => container(column![]).into(),
    };
    let working_layer: Element<'_, Message> = match working_overlay(state) {
        Some(overlay) => overlay,
        None => container(column![]).into(),
    };
    let menu_layer: Element<'_, Message> = match history_context_overlay(state) {
        Some(overlay) => overlay,
        None => container(column![]).into(),
    };
    let stash_editor_layer: Element<'_, Message> = match stash_editor_overlay(state) {
        Some(overlay) => overlay,
        None => container(column![]).into(),
    };
    let stash_list_layer: Element<'_, Message> = match stash_list_overlay(state) {
        Some(overlay) => overlay,
        None => container(column![]).into(),
    };
    stack![
        base,
        working_layer,
        toast_layer,
        menu_layer,
        stash_editor_layer,
        stash_list_layer
    ]
    .width(Fill)
    .height(Fill)
    .into()
}

/// Embedded taskbar icon, rasterized from `packaging/common/fgcommit.svg`.
///
/// Stored as PNG bytes so `iced::window::icon::from_file_data` can decode
/// it into the RGBA icon shown in the taskbar and window decorations.
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../../assets/fgcommit.png");

/// Decode the embedded PNG into a window icon.
///
/// Returns `None` (with a warning log) when decoding fails, so the app
/// still starts without an icon instead of failing at startup.
fn window_icon() -> Option<iced::window::Icon> {
    match iced::window::icon::from_file_data(WINDOW_ICON_PNG, None) {
        Ok(icon) => Some(icon),
        Err(err) => {
            log::warn!("window icon unavailable: {err}");
            None
        }
    }
}

/// Build and run the iced application.
///
/// The default window is a landscape rectangle sized for the two-pane
/// layout (400px left pane plus diff viewer), instead of the square
/// default from iced.
pub fn run() -> iced::Result {
    const DEFAULT_WINDOW_WIDTH: f32 = 1280.0;
    const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;
    const MIN_WINDOW_WIDTH: f32 = 960.0;
    const MIN_WINDOW_HEIGHT: f32 = 600.0;
    iced::application(boot, update, view)
        .subscription(subscription)
        .theme(theme)
        .title("FGCommit — Git Commit GUI")
        .window(iced::window::Settings {
            size: iced::Size::new(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
            min_size: Some(iced::Size::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)),
            position: iced::window::Position::Centered,
            icon: window_icon(),
            ..iced::window::Settings::default()
        })
        .run()
}

#[cfg(test)]
mod tests {
    use super::{
        Message, SPINNER_FRAMES, WINDOW_ICON_PNG, menu_offset, open_tab_refresh_paths,
        should_close_menu, spinner_glyph, update, window_icon, working_overlay,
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
    fn commit_options_toggle_and_close() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        assert!(!state.commit_options_open);
        let _ = update(&mut state, Message::CommitOptionsToggled);
        assert!(state.commit_options_open);
        let _ = update(&mut state, Message::CommitOptionsToggled);
        assert!(!state.commit_options_open);
        let _ = update(&mut state, Message::CommitOptionsToggled);
        let _ = update(&mut state, Message::CommitOptionsClosed);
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
        let (x, y) = menu_offset(iced::Point::ORIGIN);
        assert!(x >= 8.0 && y >= 8.0);
        let (x, y) = menu_offset(iced::Point::new(200.0, 150.0));
        assert!((x - 204.0).abs() < f32::EPSILON);
        assert!((y - 154.0).abs() < f32::EPSILON);
        let (x, y) = menu_offset(iced::Point::new(5000.0, 5000.0));
        assert!(x <= 1280.0 - 300.0 && y <= 800.0 - 480.0);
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
    fn changed_dirty_tab_reloads_diff_only() {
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
        assert_eq!(refresh[0].path, PathBuf::from("demo.txt"));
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
    fn stash_editor_opens_closes_and_tracks_input() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let _ = update(&mut state, Message::StashEditorOpened);
        assert!(state.stash_editor_open);
        assert!(!state.commit_options_open);
        let _ = update(
            &mut state,
            Message::StashMessageChanged("my stash".to_string()),
        );
        assert_eq!(state.stash_message, "my stash");
        let before = state.stash_include_untracked;
        let _ = update(&mut state, Message::StashIncludeUntrackedToggled);
        assert_eq!(state.stash_include_untracked, !before);
        let _ = update(&mut state, Message::StashEditorClosed);
        assert!(!state.stash_editor_open);
    }

    #[test]
    fn stash_list_open_load_and_close() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let _ = update(&mut state, Message::StashListOpened);
        assert!(state.stash_list_open);
        assert!(state.stash_list_loading);
        let entry = crate::git::StashEntry {
            index: 0,
            message: "my stash".to_string(),
            oid: "abc123".to_string(),
        };
        let _ = update(&mut state, Message::StashListLoaded(Ok(vec![entry])));
        assert!(!state.stash_list_loading);
        assert_eq!(state.stash_list.len(), 1);
        let _ = update(&mut state, Message::StashListClosed);
        assert!(!state.stash_list_open);
    }

    #[test]
    fn drop_stash_requires_confirm_and_escape_closes_overlays() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let _ = update(&mut state, Message::StashListOpened);
        let _ = update(&mut state, Message::DropStashRequested(0));
        assert_eq!(state.pending_stash_drop, Some(0));
        assert!(state.toast.is_some());
        let _ = update(&mut state, Message::HistoryContextMenuClosed);
        assert!(!state.stash_list_open);
        assert!(!state.stash_editor_open);
        assert_eq!(state.pending_stash_drop, None);
    }

    #[test]
    fn spinner_glyph_cycles_through_frames() {
        assert_eq!(SPINNER_FRAMES.len(), 10);
        assert_eq!(spinner_glyph(0), SPINNER_FRAMES[0]);
        assert_eq!(spinner_glyph(SPINNER_FRAMES.len()), SPINNER_FRAMES[0]);
    }

    #[test]
    fn busy_delay_shows_working_only_for_current_operation() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let seq = state.mark_busy();
        let _ = update(&mut state, Message::BusyDelayExpired(seq));
        assert!(state.working_visible);
        let _ = update(&mut state, Message::SpinnerTick);
        assert_eq!(state.spinner_frame, 1);
    }

    #[test]
    fn stale_busy_delay_keeps_indicator_hidden() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let first = state.mark_busy();
        state.clear_busy();
        let _ = update(&mut state, Message::BusyDelayExpired(first));
        assert!(!state.working_visible);
        assert!(working_overlay(&state).is_none());
    }

    #[test]
    fn spinner_tick_advances_only_when_visible() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let _ = update(&mut state, Message::SpinnerTick);
        assert_eq!(state.spinner_frame, 0);
        let seq = state.mark_busy();
        let _ = update(&mut state, Message::BusyDelayExpired(seq));
        let _ = update(&mut state, Message::SpinnerTick);
        assert_eq!(state.spinner_frame, 1);
    }

    #[test]
    fn working_overlay_renders_when_visible() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        assert!(working_overlay(&state).is_none());
        let seq = state.mark_busy();
        let _ = update(&mut state, Message::BusyDelayExpired(seq));
        assert!(working_overlay(&state).is_some());
    }

    #[test]
    fn embedded_icon_is_a_png_asset() {
        assert!(WINDOW_ICON_PNG.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(!WINDOW_ICON_PNG.is_empty());
    }

    #[test]
    fn window_icon_decodes_for_taskbar() {
        assert!(window_icon().is_some());
    }
}
