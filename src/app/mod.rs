//! Elm-style application: `Message`, `update`, `view`, `subscription`.

pub mod state;
pub mod styles;

pub use state::{AppState, DiffTab, HistoricCommitView, RowKey, ToastKind};

use crate::git::{self, CommitDetails, CommitSummary, DiffLine, FileStatus};
use crate::ui::{commit_detail, commit_panel, diff_viewer, file_list, history_panel};
use iced::widget::text_editor::{
    Action as EditorAction, Cursor as EditorCursor, Edit as EditorEdit, Position as EditorPosition,
};
use iced::widget::{button, column, container, row, scrollable, stack, text};
use iced::{Element, Fill, Shrink, Subscription, Task, Theme};
use std::path::PathBuf;
use std::time::Duration;

/// All UI events. Every variant is `Clone + Debug` for the iced runtime.
#[derive(Debug, Clone)]
pub enum Message {
    // Commit panel
    CommitTitleChanged(String),
    CommitBodyEdited(iced::widget::text_editor::Action),
    CommitPressed,
    DiscardPressed,
    CancelDiscard,
    // Change list
    FileClicked(usize),
    StageFile(usize),
    UnstageFile(usize),
    DiscardFile(usize),
    StageAll,
    UnstageAll,
    RefreshStatus,
    // Repository picker
    OpenRepo,
    RepoPicked(Option<PathBuf>),
    // History
    RefreshHistory,
    LoadMoreHistory,
    HistoryCommitClicked(String),
    HistoryFileClicked(PathBuf),
    HistoryTabSelected(usize),
    HistoryTabClosed(usize),
    BackToWorkingCopy,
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
    HistoryLoaded(Result<Vec<CommitSummary>, String>),
    CommitDetailsLoaded(String, Result<CommitDetails, String>),
    HistoryFileDiffLoaded(String, PathBuf, Result<Vec<DiffLine>, String>),
    DiffLoaded(PathBuf, Result<Vec<DiffLine>, String>),
    FileContentLoaded(PathBuf, Result<String, String>),
    StageFinished(PathBuf, Result<(), String>),
    UnstageFinished(PathBuf, Result<(), String>),
    BulkStageFinished(Result<String, String>),
    CommitFinished(Result<String, String>),
    DiscardFinished(Result<(), String>),
    DiscardFileFinished(PathBuf, Result<(), String>),
    SaveFinished(PathBuf, String, Result<(), String>),
    // Misc
    Tick,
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

fn diff_task_for(repo_path: PathBuf, rel_path: PathBuf) -> Task<Message> {
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::load_diff(&repo_path, &rel_path)).await {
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

fn stage_task(repo_path: PathBuf, rel_path: PathBuf) -> Task<Message> {
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::stage_file(&repo_path, &rel_path)).await
            {
                Ok(Ok(())) => Message::StageFinished(msg_path, Ok(())),
                Ok(Err(err)) => Message::StageFinished(msg_path, Err(format!("{err:#}"))),
                Err(err) => Message::StageFinished(msg_path, Err(format!("stage failed: {err}"))),
            }
        },
        |msg| msg,
    )
}

fn unstage_task(repo_path: PathBuf, rel_path: PathBuf) -> Task<Message> {
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::unstage_file(&repo_path, &rel_path))
                .await
            {
                Ok(Ok(())) => Message::UnstageFinished(msg_path, Ok(())),
                Ok(Err(err)) => Message::UnstageFinished(msg_path, Err(format!("{err:#}"))),
                Err(err) => {
                    Message::UnstageFinished(msg_path, Err(format!("unstage failed: {err}")))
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

fn discard_file_task(repo_path: PathBuf, rel_path: PathBuf) -> Task<Message> {
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::discard_file(&repo_path, &rel_path))
                .await
            {
                Ok(Ok(())) => Message::DiscardFileFinished(msg_path, Ok(())),
                Ok(Err(err)) => Message::DiscardFileFinished(msg_path, Err(format!("{err:#}"))),
                Err(err) => {
                    Message::DiscardFileFinished(msg_path, Err(format!("discard failed: {err}")))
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
fn history_file_diff_task(repo_path: PathBuf, oid: String, rel_path: PathBuf) -> Task<Message> {
    let msg_oid = oid.clone();
    let msg_path = rel_path.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || {
                git::load_commit_file_diff(&repo_path, &oid, &rel_path)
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
        Message::CommitPressed => {
            state.show_working_copy();
            state.pending_discard = None;
            if !state.can_commit() {
                return show_error(
                    state,
                    "Add a commit title and stage at least one file.".to_string(),
                );
            }
            state.busy = true;
            state.clear_toast();
            let repo = state.repo_path.clone();
            let title = state.commit_title.clone();
            let body = state.commit_body.text();
            Task::perform(
                async move {
                    match tokio::task::spawn_blocking(move || {
                        git::create_commit(&repo, &title, &body)
                    })
                    .await
                    {
                        Ok(Ok(id)) => Message::CommitFinished(Ok(id)),
                        Ok(Err(err)) => Message::CommitFinished(Err(format!("{err:#}"))),
                        Err(err) => Message::CommitFinished(Err(format!("commit failed: {err}"))),
                    }
                },
                |msg| msg,
            )
        }
        Message::CommitFinished(result) => {
            state.busy = false;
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
            state.busy = true;
            state.clear_toast();
            let repo = state.repo_path.clone();
            Task::perform(
                async move {
                    match tokio::task::spawn_blocking(move || git::discard_all_changes(&repo)).await
                    {
                        Ok(Ok(())) => Message::DiscardFinished(Ok(())),
                        Ok(Err(err)) => Message::DiscardFinished(Err(format!("{err:#}"))),
                        Err(err) => Message::DiscardFinished(Err(format!("discard failed: {err}"))),
                    }
                },
                |msg| msg,
            )
        }
        Message::CancelDiscard => {
            state.confirm_discard = false;
            state.pending_discard = None;
            state.clear_toast();
            Task::none()
        }
        Message::DiscardFinished(result) => {
            state.busy = false;
            state.pending_discard = None;
            match result {
                Ok(()) => {
                    log::warn!("all changes discarded in {}", state.repo_path.display());
                    state.diff_cache.clear();
                    let expiry = show_success(state, "All changes discarded.".to_string());
                    Task::batch(vec![status_task(state.repo_path.clone()), expiry])
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::FileClicked(index) => {
            // Working-copy interaction always returns to the working-copy
            // pane when a historic commit is open.
            state.show_working_copy();
            let path = match state.files.get(index) {
                Some(f) => f.path.clone(),
                None => return Task::none(),
            };
            if let Some(tab_index) = state.find_tab(&path) {
                state.active_tab = Some(tab_index);
                return Task::none();
            }
            // Serve from cache when available; otherwise load in background.
            let mut tab = DiffTab::new(path.clone());
            let mut tasks = Vec::new();
            match state.diff_cache.get(&path) {
                Some(cached) => {
                    tab.diff_lines = cached.clone();
                    tab.diff_loaded = true;
                }
                None => {
                    tasks.push(diff_task_for(state.repo_path.clone(), path.clone()));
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
            let path = match state.files.get(index) {
                Some(f) => f.path.clone(),
                None => return Task::none(),
            };
            state.busy = true;
            state.clear_toast();
            stage_task(state.repo_path.clone(), path)
        }
        Message::UnstageFile(index) => {
            state.show_working_copy();
            state.pending_discard = None;
            let path = match state.files.get(index) {
                Some(f) => f.path.clone(),
                None => return Task::none(),
            };
            state.busy = true;
            state.clear_toast();
            unstage_task(state.repo_path.clone(), path)
        }
        Message::DiscardFile(index) => {
            state.show_working_copy();
            let path = match state.files.get(index) {
                Some(f) => f.path.clone(),
                None => return Task::none(),
            };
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
            state.busy = true;
            state.clear_toast();
            discard_file_task(state.repo_path.clone(), path)
        }
        Message::DiscardFileFinished(path, result) => {
            state.busy = false;
            state.pending_discard = None;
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
                        tasks.push(diff_task_for(state.repo_path.clone(), path.clone()));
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
            state.busy = true;
            state.clear_toast();
            let repo = state.repo_path.clone();
            let files = state.files.clone();
            Task::perform(
                async move {
                    let outcome =
                        tokio::task::spawn_blocking(move || git::stage::stage_all(&repo, &files))
                            .await;
                    match outcome {
                        Ok(Ok(n)) => Message::BulkStageFinished(Ok(format!("Staged {n} file(s)."))),
                        Ok(Err(err)) => Message::BulkStageFinished(Err(format!("{err:#}"))),
                        Err(err) => {
                            Message::BulkStageFinished(Err(format!("stage all failed: {err}")))
                        }
                    }
                },
                |msg| msg,
            )
        }
        Message::UnstageAll => {
            state.show_working_copy();
            state.pending_discard = None;
            state.busy = true;
            state.clear_toast();
            let repo = state.repo_path.clone();
            let files = state.files.clone();
            Task::perform(
                async move {
                    let outcome =
                        tokio::task::spawn_blocking(move || git::stage::unstage_all(&repo, &files))
                            .await;
                    match outcome {
                        Ok(Ok(n)) => {
                            Message::BulkStageFinished(Ok(format!("Unstaged {n} file(s).")))
                        }
                        Ok(Err(err)) => Message::BulkStageFinished(Err(format!("{err:#}"))),
                        Err(err) => {
                            Message::BulkStageFinished(Err(format!("unstage all failed: {err}")))
                        }
                    }
                },
                |msg| msg,
            )
        }
        Message::StageFinished(path, result) | Message::UnstageFinished(path, result) => {
            state.busy = false;
            match result {
                Ok(()) => {
                    state.diff_cache.remove(&path);
                    // Refresh diff of the open tab for this file, if any.
                    let mut tasks = vec![status_task(state.repo_path.clone())];
                    if state.find_tab(&path).is_some() {
                        tasks.push(diff_task_for(state.repo_path.clone(), path));
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::BulkStageFinished(result) => {
            state.busy = false;
            match result {
                Ok(info) => {
                    state.diff_cache.clear();
                    let expiry = show_success(state, info);
                    let mut tasks = vec![status_task(state.repo_path.clone()), expiry];
                    for tab in &state.tabs {
                        tasks.push(diff_task_for(state.repo_path.clone(), tab.path.clone()));
                    }
                    Task::batch(tasks)
                }
                Err(err) => show_error(state, err),
            }
        }
        Message::RefreshStatus => {
            state.busy = true;
            state.clear_toast();
            status_task(state.repo_path.clone())
        }
        Message::RefreshHistory => {
            state.busy = true;
            state.clear_toast();
            history_task(state.repo_path.clone(), state.history_limit)
        }
        Message::LoadMoreHistory => {
            state.history_limit = state
                .history_limit
                .saturating_add(crate::git::history::HISTORY_PAGE_SIZE);
            state.busy = true;
            state.clear_toast();
            history_task(state.repo_path.clone(), state.history_limit)
        }
        Message::HistoryLoaded(result) => {
            state.busy = false;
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
            state.busy = true;
            state.clear_toast();
            commit_details_task(state.repo_path.clone(), oid)
        }
        Message::CommitDetailsLoaded(oid, result) => {
            state.busy = false;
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
        Message::HistoryFileClicked(path) => {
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
                history_file_diff_task(state.repo_path.clone(), oid, path)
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
        Message::StatusLoaded(result) => {
            state.busy = false;
            match result {
                Ok(files) => {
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
                    Task::none()
                }
                Err(err) => show_error(state, err),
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
                        let (lines, final_newline) = git::split_content_lines(&content);
                        tab.base_lines = lines;
                        tab.final_newline = final_newline;
                        tab.content_loaded = true;
                        tab.content_error = None;
                        if tab.diff_loaded && !tab.is_dirty() {
                            tab.rebuild_model();
                        }
                    }
                }
                Err(err) => {
                    // Expected read-only cases (binary, too large, unreadable)
                    // are already explained by the tab status line, so keep
                    // them out of the global error banner.
                    if let Some(tab) = tab_index.and_then(|i| state.tabs.get_mut(i)) {
                        tab.content_loaded = true;
                        tab.content_error = Some(err);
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
            if state.tabs.get(tab_index).is_some_and(|t| t.is_dirty()) {
                return show_info(state, "Save changes before staging.".to_string());
            }
            state.show_working_copy();
            state.pending_discard = None;
            state.busy = true;
            state.clear_toast();
            stage_task(state.repo_path.clone(), path)
        }
        Message::UnstageTab(tab_index) => {
            let path = match state.tabs.get(tab_index) {
                Some(tab) => tab.path.clone(),
                None => return Task::none(),
            };
            state.show_working_copy();
            state.pending_discard = None;
            state.busy = true;
            state.clear_toast();
            unstage_task(state.repo_path.clone(), path)
        }
        Message::DiscardTab(tab_index) => {
            state.show_working_copy();
            let path = match state.tabs.get(tab_index) {
                Some(tab) => tab.path.clone(),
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
            state.busy = true;
            state.clear_toast();
            discard_file_task(state.repo_path.clone(), path)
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
            state.busy = true;
            state.clear_toast();
            let repo = state.repo_path.clone();
            let msg_path = path.clone();
            let saved = content.clone();
            Task::perform(
                async move {
                    let outcome = tokio::task::spawn_blocking(move || {
                        git::save_file_content(&repo, &path, &content)
                    })
                    .await;
                    match outcome {
                        Ok(Ok(())) => Message::SaveFinished(msg_path, saved, Ok(())),
                        Ok(Err(err)) => {
                            Message::SaveFinished(msg_path, String::new(), Err(format!("{err:#}")))
                        }
                        Err(err) => Message::SaveFinished(
                            msg_path,
                            String::new(),
                            Err(format!("save failed: {err}")),
                        ),
                    }
                },
                |msg| msg,
            )
        }
        Message::SaveFinished(path, saved, result) => {
            state.busy = false;
            match result {
                Ok(()) => {
                    let tab_open = state.find_tab(&path).is_some();
                    if let Some(tab) = state.find_tab(&path).and_then(|i| state.tabs.get_mut(i)) {
                        let (lines, final_newline) = git::split_content_lines(&saved);
                        tab.base_lines = lines;
                        tab.final_newline = final_newline;
                        tab.clear_edits();
                    }
                    state.diff_cache.remove(&path);
                    let mut tasks = vec![
                        diff_task_for(state.repo_path.clone(), path.clone()),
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
                    state.pending_discard = None;
                    state.busy = true;
                    Task::batch(vec![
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
        Message::ToastExpired(seq) => {
            state.dismiss_expired(seq);
            Task::none()
        }
        Message::DismissToast => {
            state.clear_toast();
            state.confirm_discard = false;
            state.pending_discard = None;
            Task::none()
        }
    }
}

/// Poll the repository every 2 seconds (cheap `git status`, no `notify`).
pub fn subscription(_state: &AppState) -> Subscription<Message> {
    iced::time::every(Duration::from_secs(2)).map(|_| Message::Tick)
}

pub fn theme(_state: &AppState) -> Theme {
    Theme::Dark
}

/// Top repository bar: current path, open-folder and refresh actions.
fn repo_bar(state: &AppState) -> Element<'_, Message> {
    let path = text(state.repo_path.to_string_lossy().into_owned())
        .size(13)
        .color(styles::text_primary());
    let open = button(text("Open repo...").size(12))
        .style(styles::soft_button)
        .on_press(Message::OpenRepo)
        .padding([6, 12]);
    let status = if state.busy {
        text("Working...").size(12).color(styles::text_muted())
    } else {
        text(format!("{} file(s) changed", state.files.len()))
            .size(12)
            .color(styles::text_muted())
    };
    container(
        row![
            text("Repo:").size(13).color(styles::text_muted()),
            path,
            open,
            status
        ]
        .spacing(5)
        .align_y(iced::Alignment::Center),
    )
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
    let actions = if state.confirm_discard || state.pending_discard.is_some() {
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

/// Unified tab bar of the right pane: working-copy file tabs and open
/// historic commits side by side, like a single tab strip.
fn right_tab_bar(state: &AppState) -> Element<'_, Message> {
    if state.tabs.is_empty() && state.history_tabs.is_empty() {
        return container(
            text("No file selected. Click a file on the left.")
                .size(13)
                .color(styles::text_muted()),
        )
        .padding(10)
        .into();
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
                file_list::view(&state.files, state.busy, state.pending_discard.as_deref()),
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
    match toast_overlay(state) {
        Some(overlay) => stack![base, overlay].width(Fill).height(Fill).into(),
        None => base,
    }
}

/// Build and run the iced application.
pub fn run() -> iced::Result {
    iced::application(boot, update, view)
        .subscription(subscription)
        .theme(theme)
        .title("FGCommit — Git Commit GUI")
        .run()
}
