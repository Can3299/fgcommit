//! Central application state.

use crate::git::{CommitDetails, CommitSummary, DiffLine, FileStatus};
use iced::widget::text_editor;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// One open tab in the right-hand diff viewer.
#[derive(Debug)]
pub struct DiffTab {
    /// Repository-relative path of the file shown in this tab.
    pub path: PathBuf,
    /// Parsed diff lines (bounded by `MAX_DIFF_LINES`).
    pub diff_lines: Vec<DiffLine>,
    /// Editable workdir content of the file.
    pub editor: text_editor::Content,
    /// Whether the editor differs from the last loaded/saved content.
    pub editor_dirty: bool,
    /// Whether the diff finished loading at least once.
    pub diff_loaded: bool,
    /// Whether the editable content finished loading at least once.
    pub content_loaded: bool,
    /// When true the editor panel is visible below the diff.
    pub editor_visible: bool,
    /// Per-hunk gap indexes currently expanded in this tab.
    /// Gaps are numbered by `diff_viewer::collapse_diff_lines`.
    pub expanded_gaps: HashSet<usize>,
}

impl DiffTab {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            diff_lines: Vec::new(),
            editor: text_editor::Content::new(),
            editor_dirty: false,
            diff_loaded: false,
            content_loaded: false,
            editor_visible: false,
            expanded_gaps: HashSet::new(),
        }
    }

    /// Short file name for the tab title.
    pub fn title(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }
}

/// A historic commit open in the right pane.
///
/// `details` holds the summary + changed files; `file_diffs` caches per-file
/// diffs so reopening a file never recomputes them.
#[derive(Debug)]
pub struct HistoricCommitView {
    pub details: CommitDetails,
    pub open_file: Option<PathBuf>,
    pub file_diffs: HashMap<PathBuf, Vec<DiffLine>>,
    pub loading_diff: bool,
    /// Per-file expanded per-hunk gap indexes.
    pub expanded_gaps: HashMap<PathBuf, HashSet<usize>>,
}

impl HistoricCommitView {
    pub fn new(details: CommitDetails) -> Self {
        Self {
            details,
            open_file: None,
            file_diffs: HashMap::new(),
            loading_diff: false,
            expanded_gaps: HashMap::new(),
        }
    }

    /// Commit id of the open historic commit.
    pub fn oid(&self) -> &str {
        &self.details.summary.id
    }
}

/// Full application state (Elm-style model).
#[derive(Debug)]
pub struct AppState {
    /// Absolute path of the repository workdir.
    pub repo_path: PathBuf,
    /// Commit title (single line, required).
    pub commit_title: String,
    /// Commit body editor content (optional, multi-line).
    pub commit_body: text_editor::Content,
    /// Current change list.
    pub files: Vec<FileStatus>,
    /// Open diff tabs.
    pub tabs: Vec<DiffTab>,
    /// Index into `tabs` of the visible tab.
    pub active_tab: Option<usize>,
    /// Diff cache: repo-relative path -> parsed diff lines.
    pub diff_cache: HashMap<PathBuf, Vec<DiffLine>>,
    /// Last error shown in the red banner. `None` means no error.
    pub error: Option<String>,
    /// Last successful operation message (commit id, staged count, ...).
    pub info: Option<String>,
    /// Commit history (newest first), loaded with an explicit limit.
    pub history: Vec<CommitSummary>,
    /// How many commits the next history load requests.
    pub history_limit: usize,
    /// Cached historic commit details by full commit id.
    pub history_cache: HashMap<String, HistoricCommitView>,
    /// Historic commit currently shown in the right pane. `None` means the
    /// working-copy diff tabs are shown.
    pub selected_commit: Option<HistoricCommitView>,
    /// True while a background git task is running.
    pub busy: bool,
    /// Two-step discard confirmation flag.
    pub confirm_discard: bool,
    /// Repository-relative path awaiting per-file discard confirmation.
    /// `None` means no per-file discard is armed.
    pub pending_discard: Option<PathBuf>,
}

impl AppState {
    pub fn new(repo_path: PathBuf) -> Self {
        Self {
            repo_path,
            commit_title: String::new(),
            commit_body: text_editor::Content::new(),
            files: Vec::new(),
            tabs: Vec::new(),
            active_tab: None,
            diff_cache: HashMap::new(),
            error: None,
            info: None,
            history: Vec::new(),
            history_limit: crate::git::history::INITIAL_HISTORY_LIMIT,
            history_cache: HashMap::new(),
            selected_commit: None,
            busy: false,
            confirm_discard: false,
            pending_discard: None,
        }
    }

    /// Number of files with staged changes.
    pub fn staged_count(&self) -> usize {
        self.files.iter().filter(|f| f.staged).count()
    }

    /// Number of files with unstaged changes.
    pub fn unstaged_count(&self) -> usize {
        self.files.iter().filter(|f| f.unstaged).count()
    }

    /// Whether the commit button should be enabled.
    pub fn can_commit(&self) -> bool {
        !self.commit_title.trim().is_empty() && !self.busy && self.staged_count() > 0
    }

    /// Find the tab index showing `path`, if any.
    pub fn find_tab(&self, path: &PathBuf) -> Option<usize> {
        self.tabs.iter().position(|t| &t.path == path)
    }

    /// Drop cached diffs for paths that no longer exist in the file list,
    /// keeping the cache small and fresh.
    pub fn prune_cache(&mut self) {
        self.diff_cache
            .retain(|path, _| self.files.iter().any(|f| &f.path == path));
    }

    /// Remove tabs whose files vanished from the change list.
    pub fn prune_tabs(&mut self) {
        self.tabs
            .retain(|tab| self.files.iter().any(|f| f.path == tab.path));
        if let Some(active) = self.active_tab {
            if self.tabs.is_empty() {
                self.active_tab = None;
            } else if active >= self.tabs.len() {
                self.active_tab = Some(self.tabs.len().saturating_sub(1));
            }
        }
    }
}
