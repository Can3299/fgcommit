//! Elm-style application: `Message`, `update`, `view`, `subscription`.

pub mod state;
pub mod styles;

pub use state::{AppState, DiffTab, HistoricCommitView};

use crate::git::{self, CommitDetails, CommitSummary, DiffLine, FileStatus};
use crate::ui::{commit_detail, commit_panel, diff_viewer, file_list, history_panel};
use iced::widget::{button, column, container, row, scrollable, text};
use iced::{Element, Fill, Subscription, Task, Theme};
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
    BackToWorkingCopy,
    // Tabs / editor
    TabSelected(usize),
    TabClosed(usize),
    ToggleEditor(usize),
    FileEditorEdited(usize, iced::widget::text_editor::Action),
    SaveFile(usize),
    ToggleDiffGap(usize, usize),
    ToggleHistoryDiffGap(PathBuf, usize),
    // Background results
    StatusLoaded(Result<Vec<FileStatus>, String>),
    HistoryLoaded(Result<Vec<CommitSummary>, String>),
    CommitDetailsLoaded(String, Result<CommitDetails, String>),
    HistoryFileDiffLoaded(String, PathBuf, Result<Vec<DiffLine>, String>),
    DiffLoaded(PathBuf, Result<Vec<DiffLine>, String>),
    FileContentLoaded(usize, Result<String, String>),
    StageFinished(PathBuf, Result<(), String>),
    UnstageFinished(PathBuf, Result<(), String>),
    BulkStageFinished(Result<String, String>),
    CommitFinished(Result<String, String>),
    DiscardFinished(Result<(), String>),
    DiscardFileFinished(PathBuf, Result<(), String>),
    SaveFinished(usize, Result<(), String>),
    // Misc
    Tick,
    DismissBanner,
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

fn file_content_task(repo_path: PathBuf, tab_index: usize, rel_path: PathBuf) -> Task<Message> {
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || git::load_file_content(&repo_path, &rel_path))
                .await
            {
                Ok(Ok(content)) => Message::FileContentLoaded(tab_index, Ok(content)),
                Ok(Err(err)) => Message::FileContentLoaded(tab_index, Err(format!("{err:#}"))),
                Err(err) => {
                    Message::FileContentLoaded(tab_index, Err(format!("load task failed: {err}")))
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
            state.info = None;
            Task::none()
        }
        Message::CommitBodyEdited(action) => {
            state.commit_body.perform(action);
            Task::none()
        }
        Message::CommitPressed => {
            state.selected_commit = None;
            state.pending_discard = None;
            if !state.can_commit() {
                state.error = Some("Add a commit title and stage at least one file.".to_string());
                return Task::none();
            }
            state.busy = true;
            state.error = None;
            state.info = None;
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
                    state.info = Some(format!("Committed {short}"));
                    state.commit_title.clear();
                    state.commit_body = iced::widget::text_editor::Content::new();
                    state.diff_cache.clear();
                    state.tabs.clear();
                    state.active_tab = None;
                    state.selected_commit = None;
                    log::info!("commit created: {id}");
                    Task::batch(vec![
                        status_task(state.repo_path.clone()),
                        history_task(state.repo_path.clone(), state.history_limit),
                    ])
                }
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
            }
        }
        Message::DiscardPressed => {
            if !state.confirm_discard {
                state.confirm_discard = true;
                state.info = Some("Press Discard again to confirm, or Cancel.".to_string());
                return Task::none();
            }
            state.confirm_discard = false;
            state.busy = true;
            state.error = None;
            state.info = None;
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
            state.info = None;
            Task::none()
        }
        Message::DiscardFinished(result) => {
            state.busy = false;
            state.pending_discard = None;
            match result {
                Ok(()) => {
                    state.info = Some("All changes discarded.".to_string());
                    state.diff_cache.clear();
                    log::warn!("all changes discarded in {}", state.repo_path.display());
                    status_task(state.repo_path.clone())
                }
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
            }
        }
        Message::FileClicked(index) => {
            // Working-copy interaction always returns to the working-copy
            // pane when a historic commit is open.
            state.selected_commit = None;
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
            tasks.push(file_content_task(
                state.repo_path.clone(),
                state.tabs.len(),
                path,
            ));
            state.tabs.push(tab);
            state.active_tab = Some(state.tabs.len().saturating_sub(1));
            Task::batch(tasks)
        }
        Message::StageFile(index) => {
            state.selected_commit = None;
            state.pending_discard = None;
            let path = match state.files.get(index) {
                Some(f) => f.path.clone(),
                None => return Task::none(),
            };
            state.busy = true;
            state.error = None;
            stage_task(state.repo_path.clone(), path)
        }
        Message::UnstageFile(index) => {
            state.selected_commit = None;
            state.pending_discard = None;
            let path = match state.files.get(index) {
                Some(f) => f.path.clone(),
                None => return Task::none(),
            };
            state.busy = true;
            state.error = None;
            unstage_task(state.repo_path.clone(), path)
        }
        Message::DiscardFile(index) => {
            state.selected_commit = None;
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
                state.info = Some(format!(
                    "Press discard again to confirm discarding {}.",
                    path.display()
                ));
                return Task::none();
            }
            state.pending_discard = None;
            state.busy = true;
            state.error = None;
            state.info = None;
            discard_file_task(state.repo_path.clone(), path)
        }
        Message::DiscardFileFinished(path, result) => {
            state.busy = false;
            state.pending_discard = None;
            match result {
                Ok(()) => {
                    state.diff_cache.remove(&path);
                    state.info = Some(format!("Discarded {}.", path.display()));
                    log::warn!(
                        "discarded {} in {}",
                        path.display(),
                        state.repo_path.display()
                    );
                    let mut tasks = vec![status_task(state.repo_path.clone())];
                    if state.find_tab(&path).is_some() {
                        tasks.push(diff_task_for(state.repo_path.clone(), path));
                    }
                    Task::batch(tasks)
                }
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
            }
        }
        Message::StageAll => {
            state.selected_commit = None;
            state.pending_discard = None;
            state.busy = true;
            state.error = None;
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
            state.selected_commit = None;
            state.pending_discard = None;
            state.busy = true;
            state.error = None;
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
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
            }
        }
        Message::BulkStageFinished(result) => {
            state.busy = false;
            match result {
                Ok(info) => {
                    state.info = Some(info);
                    state.diff_cache.clear();
                    let mut tasks = vec![status_task(state.repo_path.clone())];
                    for tab in &state.tabs {
                        tasks.push(diff_task_for(state.repo_path.clone(), tab.path.clone()));
                    }
                    Task::batch(tasks)
                }
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
            }
        }
        Message::RefreshStatus => {
            state.busy = true;
            state.error = None;
            status_task(state.repo_path.clone())
        }
        Message::RefreshHistory => {
            state.busy = true;
            state.error = None;
            history_task(state.repo_path.clone(), state.history_limit)
        }
        Message::LoadMoreHistory => {
            state.history_limit = state
                .history_limit
                .saturating_add(crate::git::history::HISTORY_PAGE_SIZE);
            state.busy = true;
            state.error = None;
            history_task(state.repo_path.clone(), state.history_limit)
        }
        Message::HistoryLoaded(result) => {
            state.busy = false;
            match result {
                Ok(commits) => {
                    state.history = commits;
                    Task::none()
                }
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
            }
        }
        Message::HistoryCommitClicked(oid) => {
            if let Some(cached) = state.history_cache.get(&oid) {
                state.selected_commit = Some(HistoricCommitView {
                    details: cached.details.clone(),
                    open_file: cached.open_file.clone(),
                    file_diffs: cached.file_diffs.clone(),
                    loading_diff: false,
                    expanded_gaps: cached.expanded_gaps.clone(),
                });
                return Task::none();
            }
            state.busy = true;
            state.error = None;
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
                        .insert(oid, HistoricCommitView::new(details.clone()));
                    state.selected_commit = Some(HistoricCommitView::new(details));
                    Task::none()
                }
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
            }
        }
        Message::HistoryFileClicked(path) => {
            let oid = match state.selected_commit.as_ref() {
                Some(selected) => selected.oid().to_string(),
                None => return Task::none(),
            };
            let cached = state
                .selected_commit
                .as_ref()
                .and_then(|selected| selected.file_diffs.get(&path))
                .is_some();
            if let Some(selected) = state.selected_commit.as_mut() {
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
            let selected_oid = match state.selected_commit.as_ref() {
                Some(selected) => selected.oid().to_string(),
                None => return Task::none(),
            };
            if selected_oid != oid {
                // The user navigated elsewhere while loading; drop it.
                return Task::none();
            }
            match result {
                Ok(lines) => {
                    if let Some(selected) = state.selected_commit.as_mut() {
                        selected.file_diffs.insert(path.clone(), lines);
                        selected.loading_diff = false;
                        selected.expanded_gaps.remove(&path);
                    }
                    // Refresh the cache entry as well.
                    if let Some(cached) = state.history_cache.get_mut(&oid)
                        && let Some(selected) = state.selected_commit.as_ref()
                    {
                        cached.file_diffs = selected.file_diffs.clone();
                        cached.open_file = selected.open_file.clone();
                        cached.expanded_gaps = selected.expanded_gaps.clone();
                    }
                    Task::none()
                }
                Err(err) => {
                    if let Some(selected) = state.selected_commit.as_mut() {
                        selected.loading_diff = false;
                    }
                    state.error = Some(format!("diff failed: {err}"));
                    Task::none()
                }
            }
        }
        Message::BackToWorkingCopy => {
            state.selected_commit = None;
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
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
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
                        tab.expanded_gaps.clear();
                    }
                }
                Err(err) => {
                    // Only surface the error when the tab is still open.
                    if state.find_tab(&path).is_some() {
                        state.error = Some(format!("diff failed: {err}"));
                    }
                    if let Some(tab_index) = state.find_tab(&path)
                        && let Some(tab) = state.tabs.get_mut(tab_index)
                    {
                        tab.diff_loaded = true;
                    }
                }
            }
            Task::none()
        }
        Message::FileContentLoaded(tab_index, result) => {
            match result {
                Ok(content) => {
                    if let Some(tab) = state.tabs.get_mut(tab_index) {
                        tab.editor = iced::widget::text_editor::Content::with_text(&content);
                        tab.editor_dirty = false;
                        tab.content_loaded = true;
                    }
                }
                Err(err) => {
                    state.error = Some(err);
                    if let Some(tab) = state.tabs.get_mut(tab_index) {
                        tab.content_loaded = true;
                    }
                }
            }
            Task::none()
        }
        Message::ToggleEditor(tab_index) => {
            let mut task = Task::none();
            if let Some(tab) = state.tabs.get_mut(tab_index) {
                tab.editor_visible = !tab.editor_visible;
                if tab.editor_visible && !tab.content_loaded {
                    task = file_content_task(state.repo_path.clone(), tab_index, tab.path.clone());
                }
            }
            task
        }
        Message::FileEditorEdited(tab_index, action) => {
            if let Some(tab) = state.tabs.get_mut(tab_index) {
                tab.editor.perform(action);
                tab.editor_dirty = true;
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
            let oid = match state.selected_commit.as_ref() {
                Some(selected) => selected.oid().to_string(),
                None => return Task::none(),
            };
            if let Some(selected) = state.selected_commit.as_mut() {
                let entry = selected.expanded_gaps.entry(path.clone()).or_default();
                if !entry.remove(&gap_index) {
                    entry.insert(gap_index);
                }
            }
            if let Some(selected) = state.selected_commit.as_ref() {
                let gaps = selected.expanded_gaps.clone();
                if let Some(cached) = state.history_cache.get_mut(&oid) {
                    cached.expanded_gaps = gaps;
                }
            }
            Task::none()
        }
        Message::SaveFile(tab_index) => {
            let (path, content) = match state.tabs.get(tab_index) {
                Some(tab) => (tab.path.clone(), tab.editor.text()),
                None => return Task::none(),
            };
            state.busy = true;
            state.error = None;
            let repo = state.repo_path.clone();
            Task::perform(
                async move {
                    let outcome = tokio::task::spawn_blocking(move || {
                        git::save_file_content(&repo, &path, &content)
                    })
                    .await;
                    match outcome {
                        Ok(Ok(())) => Message::SaveFinished(tab_index, Ok(())),
                        Ok(Err(err)) => Message::SaveFinished(tab_index, Err(format!("{err:#}"))),
                        Err(err) => {
                            Message::SaveFinished(tab_index, Err(format!("save failed: {err}")))
                        }
                    }
                },
                |msg| msg,
            )
        }
        Message::SaveFinished(tab_index, result) => {
            state.busy = false;
            match result {
                Ok(()) => {
                    if let Some(tab) = state.tabs.get_mut(tab_index) {
                        tab.editor_dirty = false;
                        let path = tab.path.clone();
                        state.diff_cache.remove(&path);
                        state.info = Some("File saved.".to_string());
                        return Task::batch(vec![
                            diff_task_for(state.repo_path.clone(), path.clone()),
                            status_task(state.repo_path.clone()),
                        ]);
                    }
                    Task::none()
                }
                Err(err) => {
                    state.error = Some(err);
                    Task::none()
                }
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
                    state.selected_commit = None;
                    state.error = None;
                    state.info = None;
                    state.confirm_discard = false;
                    state.pending_discard = None;
                    state.busy = true;
                    Task::batch(vec![
                        status_task(state.repo_path.clone()),
                        history_task(state.repo_path.clone(), state.history_limit),
                    ])
                }
                Err(err) => {
                    state.error = Some(format!("{err:#}"));
                    Task::none()
                }
            }
        }
        Message::TabSelected(index) => {
            if index < state.tabs.len() {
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
        Message::DismissBanner => {
            state.error = None;
            state.info = None;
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
        .spacing(10)
        .align_y(iced::Alignment::Center),
    )
    .padding([10, 14])
    .width(Fill)
    .style(styles::card)
    .into()
}

/// Red error / green info banners with a dismiss button.
fn banner(state: &AppState) -> Option<Element<'_, Message>> {
    if let Some(error) = &state.error {
        let content = row![
            text(format!("Error: {error}")).size(13),
            button(text("Dismiss").size(12))
                .on_press(Message::DismissBanner)
                .padding([4, 10]),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center);
        Some(
            container(content)
                .padding(8)
                .width(Fill)
                .style(styles::error_banner)
                .into(),
        )
    } else if let Some(info) = &state.info {
        let dismiss = if state.confirm_discard || state.pending_discard.is_some() {
            row![
                button(text("Cancel").size(12))
                    .on_press(Message::CancelDiscard)
                    .padding([4, 10]),
                button(text("Dismiss").size(12))
                    .on_press(Message::DismissBanner)
                    .padding([4, 10]),
            ]
            .spacing(6)
        } else {
            row![
                button(text("Dismiss").size(12))
                    .on_press(Message::DismissBanner)
                    .padding([4, 10])
            ]
        };
        let content = row![text(info).size(13), dismiss]
            .spacing(10)
            .align_y(iced::Alignment::Center);
        Some(
            container(content)
                .padding(8)
                .width(Fill)
                .style(styles::info_banner)
                .into(),
        )
    } else {
        None
    }
}

pub fn view(state: &AppState) -> Element<'_, Message> {
    let mut page = column![repo_bar(state)].spacing(6);

    if let Some(b) = banner(state) {
        page = page.push(b);
    }

    // The whole left column scrolls as one page: commit panel, Changes
    // and History stay reachable together without nested scroll areas.
    let left = scrollable(
        column![
            commit_panel::view(state),
            file_list::view(&state.files, state.busy, state.pending_discard.as_deref()),
            history_panel::view(state),
        ]
        .spacing(6)
        .width(430),
    )
    .height(Fill);

    let right: Element<'_, Message> = match &state.selected_commit {
        Some(selected) => commit_detail::view(selected, state.busy),
        None => diff_viewer::view(&state.tabs, state.active_tab, state.busy),
    };

    page = page.push(row![left, right].spacing(6).height(Fill));

    container(page).padding(8).width(Fill).height(Fill).into()
}

/// Build and run the iced application.
pub fn run() -> iced::Result {
    iced::application(boot, update, view)
        .subscription(subscription)
        .theme(theme)
        .title("FGCommit — Git Commit GUI")
        .run()
}
