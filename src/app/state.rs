//! Central application state.

use crate::git::{
    ChangesStats, CommitDetails, CommitSummary, DiffLine, DiffMode, FileStatus, GitIdentity,
    IdentityProfile, LineSelection, RemoteInfo, RemoteSnapshot, RepoInfo, StashEntry, SyncGraph,
    build_inline_model, diff_covers_base, is_binary_diff, is_truncated_diff, strip_trailing_cr,
};
use crate::widgets::text_field::TextState;
use gpui::{Pixels, Point};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One inserted line in the inline diff editor.
///
/// Inserted lines have no counterpart in the loaded diff; they are anchored
/// before a base-file position (`inserted_before` key, `base_lines.len()`
/// means appended at end of file) and identified by a per-tab unique `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraLine {
    pub id: u32,
    pub text: String,
}

/// Identity of one editable row in the inline diff editor.
///
/// Base rows are stable by file position; inserted rows by anchor + id, so
/// editor contents survive line insertions and deletions around them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowKey {
    Base(usize),
    Extra { anchor: usize, id: u32 },
}

/// One open tab in the right-hand diff viewer.
///
/// The tab is a full inline editor over the workdir file: `base_lines` holds
/// the last loaded/saved content, while `line_overrides`, `deleted_lines`
/// and `inserted_before` stage unsaved edits on top of it (insertions after
/// the last line use the anchor `base_lines.len()`).
/// Removed diff lines are read-only anchors and never editable.
#[derive(Debug)]
pub struct DiffTab {
    /// Repository-relative path of the file shown in this tab.
    pub path: PathBuf,
    /// Parsed diff lines (bounded by `MAX_DIFF_LINES`).
    pub diff_lines: Vec<DiffLine>,
    /// Whether the diff finished loading at least once.
    pub diff_loaded: bool,
    /// Last loaded/saved workdir content, split into lines (no endings).
    pub base_lines: Vec<String>,
    /// Whether the loaded content ended with a trailing newline.
    pub final_newline: bool,
    /// Whether the workdir content finished loading at least once.
    pub content_loaded: bool,
    /// Load failure for the workdir content (too large, unreadable, ...).
    /// While set, inline editing is disabled.
    pub content_error: Option<String>,
    /// Base-file line kinds derived from the diff: indexes holding added lines.
    /// Every other base line is unchanged context.
    pub added_lines: HashSet<usize>,
    /// Old (HEAD-side) line number per base line, used for gap ranges.
    pub old_linenos: Vec<Option<u32>>,
    /// Read-only removed lines shown before a base position
    /// (`base_lines.len()` means after the last line).
    pub removed_before: HashMap<usize, Vec<DiffLine>>,
    /// Hunk headers shown before a base position.
    pub hunks_before: HashMap<usize, Vec<DiffLine>>,
    /// Unsaved per-line edits: base index -> replacement text.
    pub line_overrides: HashMap<usize, String>,
    /// Unsaved deletions: hidden base indexes.
    pub deleted_lines: HashSet<usize>,
    /// Unsaved insertions anchored before a base position
    /// (`base_lines.len()` means appended after the last line).
    pub inserted_before: HashMap<usize, Vec<ExtraLine>>,
    /// Counter for the next inserted-line id.
    pub next_extra_id: u32,
    /// Per-row editor contents (single-line each). Built once the tab is
    /// editable and kept in sync with `line_overrides`/`inserted_before`,
    /// so typing, cursor and focus survive re-renders.
    pub row_contents: HashMap<RowKey, TextState>,
    /// Per-hunk gap indexes currently expanded in this tab.
    /// Gaps are numbered by `diff_viewer::build_inline_items`.
    pub expanded_gaps: HashSet<usize>,
    /// True when a background reload arrived while the tab had unsaved
    /// edits, so colors/anchors may lag behind the edits.
    pub stale_model: bool,
    /// Last observed workdir fingerprint (mtime + size) for this file.
    /// `None` means the file was never successfully snapshotted (new tab
    /// or previously missing/unreadable).
    pub disk_mtime: Option<SystemTime>,
    /// Last observed workdir file size in bytes (companion of `disk_mtime`).
    pub disk_size: u64,
    /// Which sides this tab's diff spans (Combined/Staged/Unstaged).
    pub diff_mode: DiffMode,
    /// Lines chosen for partial staging in the Unstaged/Combined diff.
    pub selected_lines: LineSelection,
}

/// Keep only the first line of a text.
///
/// Row editors are single-line and show lines without `\r`; pasted or split
/// line breaks become separate rows. Stripped carriage returns are restored
/// on save from the replaced base line or the file ending.
fn single_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_string()
}

impl DiffTab {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            diff_lines: Vec::new(),
            diff_loaded: false,
            base_lines: Vec::new(),
            final_newline: true,
            content_loaded: false,
            content_error: None,
            added_lines: HashSet::new(),
            old_linenos: Vec::new(),
            removed_before: HashMap::new(),
            hunks_before: HashMap::new(),
            line_overrides: HashMap::new(),
            deleted_lines: HashSet::new(),
            inserted_before: HashMap::new(),
            next_extra_id: 0,
            row_contents: HashMap::new(),
            expanded_gaps: HashSet::new(),
            stale_model: false,
            disk_mtime: None,
            disk_size: 0,
            diff_mode: DiffMode::Combined,
            selected_lines: LineSelection::default(),
        }
    }

    /// Toggle one added line (by new-side line number) in the partial
    /// staging selection.
    pub fn toggle_added_line(&mut self, new_no: u32) {
        if !self.selected_lines.added.remove(&new_no) {
            self.selected_lines.added.insert(new_no);
        }
    }

    /// Toggle one removed line (by old-side line number) in the partial
    /// staging selection.
    pub fn toggle_removed_line(&mut self, old_no: u32) {
        if !self.selected_lines.removed.remove(&old_no) {
            self.selected_lines.removed.insert(old_no);
        }
    }

    /// Whether the given added line is selected for partial staging.
    pub fn is_added_selected(&self, new_no: u32) -> bool {
        self.selected_lines.added.contains(&new_no)
    }

    /// Whether the given removed line is selected for partial staging.
    pub fn is_removed_selected(&self, old_no: u32) -> bool {
        self.selected_lines.removed.contains(&old_no)
    }

    /// Record the current on-disk fingerprint of this tab's file.
    ///
    /// Called after content is loaded or saved so later polls can tell
    /// external edits apart from an unchanged file. Missing or unreadable
    /// files reset the snapshot so the next poll treats them as changed.
    pub fn snapshot_disk_state(&mut self, repo_path: &Path) {
        let absolute = repo_path.join(&self.path);
        match std::fs::metadata(&absolute) {
            Ok(meta) => {
                self.disk_mtime = meta.modified().ok();
                self.disk_size = meta.len();
            }
            Err(_) => {
                self.disk_mtime = None;
                self.disk_size = 0;
            }
        }
    }

    /// Whether the workdir file differs from the last snapshot.
    ///
    /// Compares current mtime + size against the stored fingerprint without
    /// reading file contents, so status polls stay cheap. A tab without a
    /// snapshot, or one whose file vanished, counts as changed so the UI
    /// reloads instead of showing stale content.
    pub fn disk_changed(&self, repo_path: &Path) -> bool {
        let absolute = repo_path.join(&self.path);
        match std::fs::metadata(&absolute) {
            Ok(meta) => {
                let mtime = meta.modified().ok();
                let size = meta.len();
                match self.disk_mtime {
                    None => true,
                    Some(known) => match mtime {
                        None => true,
                        Some(current) => current != known || size != self.disk_size,
                    },
                }
            }
            Err(_) => self.disk_mtime.is_some() || self.content_loaded,
        }
    }

    /// Short file name for the tab title.
    pub fn title(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }

    /// Whether any unsaved inline edit exists.
    pub fn is_dirty(&self) -> bool {
        !self.line_overrides.is_empty()
            || !self.deleted_lines.is_empty()
            || !self.inserted_before.is_empty()
    }

    /// Whether the tab can be edited inline right now.
    ///
    /// Editing requires loaded content without errors, a complete
    /// (non-truncated, non-binary) diff model, and a base file that the
    /// diff fully covers so saving cannot drop lines. Empty files with no
    /// diff are editable so content can be added.
    pub fn can_edit_inline(&self) -> bool {
        // The staged view shows index blobs, not the workdir file the
        // inline editor would save back; it stays read-only.
        self.diff_mode != DiffMode::Staged
            && self.content_loaded
            && self.content_error.is_none()
            && self.diff_loaded
            && (!self.diff_lines.is_empty() || self.base_lines.is_empty())
            && !is_truncated_diff(&self.diff_lines)
            && !is_binary_diff(&self.diff_lines)
            && diff_covers_base(&self.diff_lines, self.base_lines.len())
    }

    /// Drop every unsaved edit and reset model flags.
    pub fn clear_edits(&mut self) {
        self.line_overrides.clear();
        self.deleted_lines.clear();
        self.inserted_before.clear();
        self.stale_model = false;
        self.build_contents();
    }

    /// Rebuild diff-derived anchors from the loaded diff and base.
    ///
    /// Called once both sides finished loading and whenever a fresh diff
    /// arrives for a clean tab. Dirty tabs keep their anchors so unsaved
    /// edits never shift under the user.
    pub fn rebuild_model(&mut self) {
        // A fresh diff invalidates line-number selections made on the
        // previous one.
        self.selected_lines = LineSelection::default();
        let model = build_inline_model(&self.diff_lines, self.base_lines.len());
        self.added_lines = model.added_lines;
        self.old_linenos = model.old_linenos;
        self.removed_before = model.removed_before;
        self.hunks_before = model.hunks_before;
        self.expanded_gaps.clear();
        self.stale_model = false;
        self.build_contents();
    }

    /// (Re)build per-row editor contents from the current texts.
    ///
    /// Rows always hold a single line; multi-line pastes are split into
    /// rows by the update loop. Non-editable tabs keep no contents.
    pub fn build_contents(&mut self) {
        self.row_contents.clear();
        if !self.can_edit_inline() {
            return;
        }
        for (idx, base) in self.base_lines.iter().enumerate() {
            if self.deleted_lines.contains(&idx) {
                continue;
            }
            let text = self
                .line_overrides
                .get(&idx)
                .map_or(base.as_str(), String::as_str);
            self.row_contents
                .insert(RowKey::Base(idx), TextState::new(single_line(text)));
        }
        let anchors: Vec<usize> = self.inserted_before.keys().copied().collect();
        for anchor in anchors {
            if let Some(extras) = self.inserted_before.get(&anchor) {
                for extra in extras {
                    self.row_contents.insert(
                        RowKey::Extra {
                            anchor,
                            id: extra.id,
                        },
                        TextState::new(single_line(&extra.text)),
                    );
                }
            }
        }
    }

    /// Current single-line text held by a row editor.
    pub fn row_text(&self, key: RowKey) -> String {
        self.row_contents
            .get(&key)
            .map_or(String::new(), |state| state.text().to_string())
    }

    /// Replace a row editor with fresh content (cursor moves to the end).
    pub fn set_row_text(&mut self, key: RowKey, text: &str) {
        self.row_contents
            .insert(key, TextState::new(single_line(text)));
    }

    /// Push a row editor's text into the save model (`line_overrides` or the
    /// matching inserted line).
    ///
    /// Comparison ignores a trailing `\r` on the base line because editors
    /// display CRLF lines without it; the save path restores the ending.
    pub fn sync_row(&mut self, key: RowKey) {
        let text = self.row_text(key);
        match key {
            RowKey::Base(idx) => {
                let base = self.base_lines.get(idx).cloned().unwrap_or_default();
                if text == strip_trailing_cr(&base) {
                    self.line_overrides.remove(&idx);
                } else {
                    self.line_overrides.insert(idx, text);
                }
            }
            RowKey::Extra { anchor, id } => {
                if let Some(extras) = self.inserted_before.get_mut(&anchor)
                    && let Some(extra) = extras.iter_mut().find(|e| e.id == id)
                {
                    extra.text = text;
                }
            }
        }
    }

    /// Total number of inserted (extra) lines across all anchors.
    pub fn inserted_line_count(&self) -> usize {
        self.inserted_before.values().map(Vec::len).sum()
    }

    /// Drop a row absorbed by a neighbor (its text was merged elsewhere).
    fn remove_row_key(&mut self, key: RowKey) {
        match key {
            RowKey::Base(idx) => self.absorb_base(idx),
            RowKey::Extra { anchor, id } => self.remove_extra(anchor, id),
        }
    }

    /// Split a row editor's lines into a kept first line plus inserted
    /// rows after it (master `break_row`). Returns the new extra-row keys
    /// in order. `Err(())` when the inserted-line cap would be exceeded;
    /// the caller rolls back with [`DiffTab::build_contents`].
    pub fn break_row_lines(&mut self, key: RowKey, lines: Vec<String>) -> Result<Vec<RowKey>, ()> {
        let Some((first, rest)) = lines.split_first() else {
            return Ok(Vec::new());
        };
        if rest.is_empty() {
            self.sync_row(key);
            return Ok(Vec::new());
        }
        if self.inserted_line_count().saturating_add(rest.len()) > crate::git::diff::MAX_DIFF_LINES
        {
            return Err(());
        }
        self.set_row_text(key, first);
        self.sync_row(key);
        let (anchor, start_pos) = match key {
            RowKey::Base(idx) => (idx.saturating_add(1).min(self.base_lines.len()), 0),
            RowKey::Extra { anchor, id } => {
                let pos = self.inserted_before.get(&anchor).map_or(0, |extras| {
                    extras
                        .iter()
                        .position(|e| e.id == id)
                        .map_or(extras.len(), |i| i.saturating_add(1))
                });
                (anchor, pos)
            }
        };
        let mut created = Vec::with_capacity(rest.len());
        for (offset, line) in rest.iter().enumerate() {
            let id = self.insert_extra_at(anchor, start_pos.saturating_add(offset), line.clone());
            created.push(RowKey::Extra { anchor, id });
        }
        Ok(created)
    }

    /// Enter at `caret` (byte offset): split the row, returning the new
    /// extra row to focus. `Err(())` on the inserted-line cap.
    pub fn split_row_at(&mut self, key: RowKey, caret: usize) -> Result<RowKey, ()> {
        let text = self.row_text(key);
        let mut caret = caret.min(text.len());
        while caret > 0 && !text.is_char_boundary(caret) {
            caret -= 1;
        }
        let lines = vec![text[..caret].to_string(), text[caret..].to_string()];
        match self.break_row_lines(key, lines) {
            Ok(mut created) => Ok(created.pop().unwrap_or(key)),
            Err(()) => Err(()),
        }
    }

    /// Multi-line paste into a row, replacing `selection`. Returns the
    /// row that should hold the caret afterwards (the last inserted row
    /// the paste reached, or the row itself for single-line pastes).
    /// `Err(())` on the inserted-line cap.
    pub fn paste_into_row(
        &mut self,
        key: RowKey,
        selection: std::ops::Range<usize>,
        clipboard: &str,
    ) -> Result<RowKey, ()> {
        let text = self.row_text(key);
        let snap = |offset: usize| {
            let mut offset = offset.min(text.len());
            while offset > 0 && !text.is_char_boundary(offset) {
                offset -= 1;
            }
            offset
        };
        let start = snap(selection.start);
        let end = snap(selection.end.max(start));
        // Bound the payload before splitting: a huge clipboard must not
        // allocate an unbounded line vector on the UI thread. Over-cap
        // pastes are truncated here and still subject to the inserted-line
        // cap in `break_row_lines`.
        let capped: String = clipboard.chars().take(128 * 1024).collect();
        let inserted = crate::widgets::text_area::sanitize_multi_line(&capped);
        let caret_byte = start + inserted.len();
        let full = format!("{}{}{}", &text[..start], inserted, &text[end..]);
        let focus_line = full[..caret_byte].matches('\n').count();
        let lines: Vec<String> = full.split('\n').map(|l| l.to_string()).collect();
        let created = self.break_row_lines(key, lines)?;
        Ok(match focus_line {
            0 => key,
            line => created.get(line - 1).copied().unwrap_or(key),
        })
    }

    /// Backspace at a row start: merge the row into the previous visible
    /// row, caret at the junction. Returns the row to focus, or `None`
    /// when the first row was removed. (Master `merge_up`.)
    pub fn merge_up(&mut self, key: RowKey) -> Option<RowKey> {
        let current = self.row_text(key);
        let prev_key = self.prev_key(key)?;
        let prev_text = self.row_text(prev_key);
        let junction = prev_text.len();
        let combined = format!("{prev_text}{current}");
        if let Some(state) = self.row_contents.get_mut(&prev_key) {
            *state = TextState::new(single_line(&combined));
            state.move_to(junction);
        }
        self.remove_row_key(key);
        self.sync_row(prev_key);
        Some(prev_key)
    }

    /// Backspace at the start of the first row: an empty row vanishes.
    /// Returns true when the row was removed. (Master `merge_up` tail.)
    pub fn remove_first_row_if_empty(&mut self, key: RowKey) -> bool {
        if self.prev_key(key).is_none() && self.row_text(key).is_empty() {
            self.remove_row_key(key);
            true
        } else {
            false
        }
    }

    /// Delete at a row end: merge the next visible row into this one,
    /// caret at the junction. Returns false when there is no next row.
    /// (Master `merge_down`.)
    pub fn merge_down(&mut self, key: RowKey) -> bool {
        let Some(next_key) = self.next_key(key) else {
            return false;
        };
        let current = self.row_text(key);
        let junction = current.len();
        let following = self.row_text(next_key);
        let combined = format!("{current}{following}");
        if let Some(state) = self.row_contents.get_mut(&key) {
            *state = TextState::new(single_line(&combined));
            state.move_to(junction);
        }
        self.remove_row_key(next_key);
        self.sync_row(key);
        true
    }

    /// Insert an inserted line at `pos` within an anchor (`anchor` clamped by
    /// the caller to `0..=base_lines.len()`). Returns the new line id.
    pub fn insert_extra_at(&mut self, anchor: usize, pos: usize, text: String) -> u32 {
        let id = self.next_extra_id;
        self.next_extra_id = self.next_extra_id.saturating_add(1);
        let entry = self.inserted_before.entry(anchor).or_default();
        let clamped = pos.min(entry.len());
        entry.insert(
            clamped,
            ExtraLine {
                id,
                text: single_line(&text),
            },
        );
        self.row_contents.insert(
            RowKey::Extra { anchor, id },
            TextState::new(single_line(&text)),
        );
        id
    }

    /// Forget an inserted line and its editor.
    pub fn remove_extra(&mut self, anchor: usize, id: u32) {
        if let Some(extras) = self.inserted_before.get_mut(&anchor) {
            extras.retain(|e| e.id != id);
            if extras.is_empty() {
                self.inserted_before.remove(&anchor);
            }
        }
        self.row_contents.remove(&RowKey::Extra { anchor, id });
    }

    /// Hide a base line absorbed by a neighbor (merge) and drop its editor.
    pub fn absorb_base(&mut self, idx: usize) {
        self.deleted_lines.insert(idx);
        self.line_overrides.remove(&idx);
        self.row_contents.remove(&RowKey::Base(idx));
    }

    /// Visible editable units in layout order (inserted lines interleaved at
    /// their anchors, absorbed base lines omitted).
    fn ordered_keys(&self) -> Vec<RowKey> {
        let mut keys = Vec::new();
        for anchor in 0..=self.base_lines.len() {
            if let Some(extras) = self.inserted_before.get(&anchor) {
                keys.extend(extras.iter().map(|e| RowKey::Extra { anchor, id: e.id }));
            }
            if anchor < self.base_lines.len() && !self.deleted_lines.contains(&anchor) {
                keys.push(RowKey::Base(anchor));
            }
        }
        keys
    }

    /// Previous visible editable row in layout order, if any.
    pub fn prev_key(&self, key: RowKey) -> Option<RowKey> {
        let keys = self.ordered_keys();
        keys.iter()
            .position(|k| *k == key)
            .and_then(|pos| pos.checked_sub(1).and_then(|p| keys.get(p).copied()))
    }

    /// Next visible editable row in layout order, if any.
    pub fn next_key(&self, key: RowKey) -> Option<RowKey> {
        let keys = self.ordered_keys();
        keys.iter()
            .position(|k| *k == key)
            .and_then(|pos| keys.get(pos.saturating_add(1)).copied())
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
    /// Path whose diff is currently loading, if any. Per-path (not a bool)
    /// so a fast-arriving diff for file A cannot clear file B's spinner.
    pub loading_diff_path: Option<PathBuf>,
    /// Per-file expanded per-hunk gap indexes.
    pub expanded_gaps: HashMap<PathBuf, HashSet<usize>>,
}

impl HistoricCommitView {
    pub fn new(details: CommitDetails) -> Self {
        Self {
            details,
            open_file: None,
            file_diffs: HashMap::new(),
            loading_diff_path: None,
            expanded_gaps: HashMap::new(),
        }
    }

    /// Commit id of the open historic commit.
    pub fn oid(&self) -> &str {
        &self.details.summary.id
    }

    /// Short tab title: short id plus a truncated commit title.
    pub fn tab_title(&self) -> String {
        const MAX_TITLE_CHARS: usize = 24;
        let title: String = self
            .details
            .summary
            .title
            .chars()
            .take(MAX_TITLE_CHARS)
            .collect();
        if title.is_empty() {
            self.details.summary.short_id.clone()
        } else {
            format!("{} {}", self.details.summary.short_id, title)
        }
    }
}

/// Open state of the history right-click context menu.
///
/// `position` is the last cursor position seen over a history row when the
/// menu was opened, so the menu renders next to the mouse instead of
/// centered on the screen.
#[derive(Debug, Clone)]
pub struct HistoryContextMenu {
    /// Full commit id the menu acts on.
    pub oid: String,
    /// Cursor position the menu is anchored to.
    pub position: Point<Pixels>,
}

/// Open state of the repositories-sidebar right-click menu: the
/// repository it acts on (custom initials / color, path change,
/// removal from the list) and the cursor position it is anchored to.
#[derive(Debug, Clone)]
pub struct RepositoryContextMenu {
    /// Canonical repository workdir the menu acts on.
    pub repo: PathBuf,
    /// Cursor position the menu is anchored to.
    pub position: Point<Pixels>,
}

/// Severity of a floating toast notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Neutral guidance (confirmations, hints).
    Info,
    /// Completed operation (committed, saved, staged, discarded).
    Success,
    /// Failed operation.
    Error,
}

/// One floating toast notification.
///
/// Toasts render above the content near the bottom edge and disappear on
/// their own; only confirmation prompts stay until dismissed. `seq`
/// identifies the toast so a stale expiry timer cannot clear its successor.
#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub seq: u64,
}

/// Folder name of a repository path, lossily decoded. Falls back to the
/// whole path display for roots and other nameless paths.
fn repository_folder_name(path: &Path) -> String {
    match path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
    {
        Some(name) => name,
        None => path.display().to_string(),
    }
}

/// Split a folder name into word segments on non-alphanumeric
/// boundaries and camelCase transitions (`FGCommit` -> `FG`, `Commit`;
/// `my-project` -> `my`, `project`).
fn repository_word_segments(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    for (index, ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            continue;
        }
        if !current.is_empty() && ch.is_uppercase() {
            let prev = chars[index - 1];
            let next_is_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            let boundary = (prev.is_lowercase() || prev.is_numeric())
                || (prev.is_uppercase() && next_is_lower);
            if boundary {
                segments.push(std::mem::take(&mut current));
            }
        }
        current.push(*ch);
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// First alphabetic character of a segment, uppercased (first char of
/// the full uppercase mapping, so expansions stay a single letter).
fn segment_initial(segment: &str) -> Option<char> {
    segment
        .chars()
        .find(|ch| ch.is_alphabetic())
        .and_then(|ch| ch.to_uppercase().next())
}

/// Short capital-letter monogram shown in a sidebar repository box:
/// the initials of the first two word segments of the folder name
/// (`my-project` -> `MP`, `FGCommit` -> `FC`). A single word keeps its
/// first two letters (`fgcommit` -> `FG`). Names without letters fall
/// back to `"?"`.
pub fn repository_initials(path: &Path) -> String {
    let name = repository_folder_name(path);
    let initials: Vec<char> = repository_word_segments(&name)
        .iter()
        .filter_map(|segment| segment_initial(segment))
        .take(2)
        .collect();
    if initials.len() >= 2 {
        return initials.into_iter().collect();
    }
    let letters: String = name
        .chars()
        .filter(|ch| ch.is_alphabetic())
        .flat_map(char::to_uppercase)
        .take(2)
        .collect();
    if letters.is_empty() {
        "?".to_string()
    } else {
        letters
    }
}

/// Validate user-entered avatar initials from the repository menu:
/// blank text clears the override (`Ok(None)`, automatic initials),
/// otherwise 1–3 letters are required and stored uppercased.
pub fn validate_repository_initials(text: &str) -> Result<Option<String>, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let letters: Vec<char> = trimmed.chars().collect();
    if letters.len() > 3 || !letters.iter().all(|ch| ch.is_alphabetic()) {
        return Err("Initials must be 1-3 letters.");
    }
    Ok(Some(
        trimmed
            .chars()
            .flat_map(char::to_uppercase)
            .collect::<String>(),
    ))
}

/// Stable index for avatar coloring: FNV-1a over the lossy path text,
/// so a repository keeps its color across runs, reordering, and
/// removals of other repositories. The caller reduces it modulo its
/// palette size.
pub fn repository_color_index(path: &Path) -> usize {
    stable_color_index(&path.to_string_lossy())
}

/// Stable FNV-1a hash of arbitrary text, used to pick a stable avatar
/// color for a git identity (keyed by email) across runs.
pub fn stable_color_index(text: &str) -> usize {
    let mut hash: u32 = 0x811c9dc5;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash as usize
}

/// Monogram shown in the Remote profile footer avatar: the initials
/// of the first two words of the display name (`Jane Doe` -> `JD`;
/// a single word keeps its first two letters, `jane` -> `JA`). Falls
/// back to the email local part when the name has no letters, and to
/// `"?"` when neither source has any.
pub fn identity_initials(name: Option<&str>, email: Option<&str>) -> String {
    fn initials_from(text: &str) -> String {
        let segments = repository_word_segments(text);
        let initials: Vec<char> = segments
            .iter()
            .filter_map(|segment| segment_initial(segment))
            .take(2)
            .collect();
        if initials.len() >= 2 {
            return initials.into_iter().collect();
        }
        text.chars()
            .filter(|ch| ch.is_alphabetic())
            .flat_map(char::to_uppercase)
            .take(2)
            .collect()
    }
    if let Some(name) = name {
        let initials = initials_from(name);
        if !initials.is_empty() {
            return initials;
        }
    }
    if let Some(email) = email {
        let local = email.split('@').next().unwrap_or_default();
        let initials = initials_from(local);
        if !initials.is_empty() {
            return initials;
        }
    }
    "?".to_string()
}

/// Move the remote at `from` so it lands at original index `to`
/// (same semantics as [`AppState::move_repository`], so adjacent
/// up/down moves swap). Returns false for identity/out-of-range moves.
pub fn move_remote(remotes: &mut Vec<RemoteInfo>, from: usize, to: usize) -> bool {
    if from == to || from >= remotes.len() || to >= remotes.len() {
        return false;
    }
    let remote = remotes.remove(from);
    let insert_at = to.min(remotes.len());
    remotes.insert(insert_at, remote);
    true
}

/// Reorder `remotes` to match the saved display order `ordered_names`:
/// listed remotes come first in list order, unlisted remotes keep
/// their incoming relative order, and stale names are ignored.
pub fn reorder_remotes(remotes: &mut [RemoteInfo], ordered_names: &[String]) {
    remotes.sort_by_key(|remote| {
        ordered_names
            .iter()
            .position(|name| name == &remote.name)
            .unwrap_or(usize::MAX)
    });
}

/// Which right-hand panel is open. Modelling the panels as one enum
/// (instead of a boolean per panel) makes "both panels open"
/// unrepresentable: opening one always replaces the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RightPanel {
    #[default]
    None,
    Repositories,
    Remote,
}

impl RightPanel {
    /// Stable string used in the persisted repositories store (v2).
    pub fn as_str(self) -> &'static str {
        match self {
            RightPanel::None => "none",
            RightPanel::Repositories => "repositories",
            RightPanel::Remote => "remote",
        }
    }

    /// Parse a persisted panel name; the legacy `"origin"` spelling
    /// (written before the panel was renamed to Remote) is still
    /// accepted. Unknown values fall back to [`RightPanel::None`]
    /// rather than failing the whole store load.
    pub fn from_stored_str(value: &str) -> Self {
        match value {
            "repositories" => RightPanel::Repositories,
            "remote" | "origin" => RightPanel::Remote,
            _ => RightPanel::None,
        }
    }
}

/// A remote operation the Remote panel can run (or is collecting
/// credentials for).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOpKind {
    Fetch,
    Pull,
    Push,
    ForcePush,
}

impl RemoteOpKind {
    pub fn label(self) -> &'static str {
        match self {
            RemoteOpKind::Fetch => "Fetch",
            RemoteOpKind::Pull => "Pull",
            RemoteOpKind::Push => "Push",
            RemoteOpKind::ForcePush => "Force Push",
        }
    }
}

/// Inline form currently shown in the Remote panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteForm {
    #[default]
    None,
    AddRemote,
    EditRemote,
    RenameRemote,
    Credentials,
}

/// Remote panel model: remote list + selection, sync graph,
/// identity, in-flight operation, inline forms and session-only
/// credential state. Framework-agnostic (no GPUI types); text entry
/// lives in `TextFieldView` entities owned by the view layer, which
/// mirrors non-secret text in here.
#[derive(Debug, Clone, Default)]
pub struct RemoteState {
    pub remotes: Vec<RemoteInfo>,
    pub selected_remote: Option<String>,
    pub sync: Option<SyncGraph>,
    pub identity: GitIdentity,
    pub has_credential_helper: bool,
    /// Remote operation currently running in the background, if any.
    /// Remote actions stay disabled while this is set.
    pub op_running: Option<RemoteOpKind>,
    pub form: RemoteForm,
    /// Operation waiting for interactive credentials (collected on the
    /// foreground thread before the background task starts).
    pub pending_op: Option<RemoteOpKind>,
    /// Whether this attempt already used its single auth re-prompt.
    pub auth_reprompted: bool,
    /// Last remote-panel error, shown inline until the next success.
    pub error: Option<String>,
    /// Session-only username (mirrored from the credential field).
    pub session_username: Option<String>,
    /// Session-only password/token. Never persisted, never logged;
    /// cleared on repository switch and on authentication failure.
    pub session_password: Option<String>,
    /// SSH key path typed into the credential fields (non-secret).
    pub credential_ssh_key: String,
    /// Whether the remote selector dropdown (anchored under the panel
    /// header) is open. Mutually exclusive with the profile dropdown.
    pub remote_dropdown_open: bool,
    /// Whether the remote Settings modal popup is open.
    pub remote_settings_open: bool,
    /// Whether the profile switcher dropdown (above the footer) is open.
    pub profile_dropdown_open: bool,
    /// Whether the Manage Account modal popup is open.
    pub profile_settings_open: bool,
    /// Whether the account dropdown inside the Manage Account popup
    /// is open.
    pub profile_account_dropdown_open: bool,
    /// Profile editor mode: true when the fields describe a brand-new
    /// preset rather than an edit of an existing/current identity.
    pub profile_draft_is_new: bool,
    /// The saved preset the profile editor started from, when editing
    /// one; `None` when adding a preset or editing the current
    /// (not yet saved) repository identity.
    pub profile_draft_original: Option<IdentityProfile>,
    /// Draft name mirrored from the profile name editor entity; the
    /// entity stays the submit-time source, this mirror drives the
    /// dirty state and the live avatar in the Manage Account popup.
    pub profile_draft_name: String,
    /// Draft email mirrored from the profile email editor entity.
    pub profile_draft_email: String,
    /// Snapshot the current draft was loaded from (a saved preset, the
    /// unsaved current repository identity, or an empty profile for a
    /// new account). `None` means no account is loaded, so the detail
    /// section stays hidden until one is selected or added.
    pub profile_draft_baseline: Option<IdentityProfile>,
    /// Random avatar palette index assigned once when the user starts
    /// typing a name for a brand-new account (before any email exists
    /// to derive a stable avatar color from); `None` until then and
    /// for drafts of existing accounts.
    pub profile_draft_avatar_color_index: Option<usize>,
}

impl RemoteState {
    /// Apply a freshly loaded local snapshot: refresh remotes, sync
    /// graph, identity and helper flag, keeping the selection when
    /// the selected remote still exists (the snapshot already fell
    /// back to the default remote when it does not).
    pub fn apply_snapshot(&mut self, snapshot: RemoteSnapshot) {
        let previous = self.selected_remote.clone();
        self.remotes = snapshot.remotes;
        self.selected_remote = snapshot.effective_remote;
        self.sync = Some(snapshot.sync);
        self.identity = snapshot.identity;
        self.has_credential_helper = snapshot.has_credential_helper;
        if previous != self.selected_remote && self.pending_op.is_none() {
            // Selection changed underneath us (remote removed or the
            // repository switched): drop stale form/prompt state.
            if self.form == RemoteForm::Credentials {
                self.form = RemoteForm::None;
            }
        }
    }

    /// The selected remote's stored info, if any.
    pub fn selected_info(&self) -> Option<&RemoteInfo> {
        let selected = self.selected_remote.as_ref()?;
        self.remotes.iter().find(|remote| &remote.name == selected)
    }

    /// Drop every session credential (repository switch, auth failure,
    /// explicit clear). The masked password field is cleared by the
    /// view layer alongside this.
    pub fn clear_session_credentials(&mut self) {
        self.session_username = None;
        self.session_password = None;
    }

    /// Reset for a new repository: remotes and selection are reloaded
    /// by the next snapshot, and no credential or pending operation
    /// may leak across repositories.
    pub fn reset_for_repo_switch(&mut self) {
        *self = RemoteState::default();
    }

    /// Close every Remote dropdown and settings popup.
    pub fn close_popups(&mut self) {
        self.remote_dropdown_open = false;
        self.remote_settings_open = false;
        self.profile_dropdown_open = false;
        self.profile_settings_open = false;
        self.profile_account_dropdown_open = false;
    }

    /// Toggle the remote selector dropdown, closing the profile
    /// dropdown (only one popover may be open at a time).
    pub fn toggle_remote_dropdown(&mut self) {
        self.remote_dropdown_open = !self.remote_dropdown_open;
        if self.remote_dropdown_open {
            self.profile_dropdown_open = false;
        }
    }

    /// Toggle the profile switcher dropdown, closing the remote
    /// selector (only one popover may be open at a time).
    pub fn toggle_profile_dropdown(&mut self) {
        self.profile_dropdown_open = !self.profile_dropdown_open;
        if self.profile_dropdown_open {
            self.remote_dropdown_open = false;
        }
    }

    /// Open the remote Settings popup, closing both dropdowns.
    pub fn open_remote_settings(&mut self) {
        self.remote_dropdown_open = false;
        self.profile_dropdown_open = false;
        self.remote_settings_open = true;
    }

    /// Start a Manage Account draft: record the loaded baseline, the
    /// saved preset being edited (if any) and new-account mode, and
    /// reset the mirrored draft text to the baseline. The account
    /// dropdown closes whenever a draft is (re)loaded.
    pub fn begin_profile_draft(
        &mut self,
        baseline: Option<IdentityProfile>,
        original: Option<IdentityProfile>,
        is_new: bool,
    ) {
        match &baseline {
            Some(profile) => {
                self.profile_draft_name = profile.name.clone();
                self.profile_draft_email = profile.email.clone();
            }
            None => {
                self.profile_draft_name.clear();
                self.profile_draft_email.clear();
            }
        }
        self.profile_draft_baseline = baseline;
        self.profile_draft_original = original;
        self.profile_draft_is_new = is_new;
        self.profile_draft_avatar_color_index = None;
        self.profile_account_dropdown_open = false;
    }

    /// Assign the random avatar color for a new-account draft the
    /// first time its name becomes non-empty; later calls (and calls
    /// for existing-account drafts) leave the draft untouched, so
    /// the color stays stable while the user keeps typing.
    pub fn note_profile_draft_name_typed(&mut self, color_index: usize) {
        if self.profile_draft_is_new
            && self.profile_draft_avatar_color_index.is_none()
            && !self.profile_draft_name.trim().is_empty()
        {
            self.profile_draft_avatar_color_index = Some(color_index);
        }
    }

    /// Whether the mirrored draft text differs from the loaded
    /// baseline (compared trimmed, matching identity validation, so
    /// whitespace-only edits stay clean). `false` when no account is
    /// loaded, because the detail section is hidden then.
    pub fn profile_draft_dirty(&self) -> bool {
        let Some(baseline) = &self.profile_draft_baseline else {
            return false;
        };
        self.profile_draft_name.trim() != baseline.name.trim()
            || self.profile_draft_email.trim() != baseline.email.trim()
    }

    /// Reset the mirrored draft to the loaded baseline and return the
    /// baseline name/email for the view layer to load into the editor
    /// entities. A new-account draft discards back to blank fields.
    pub fn discard_profile_draft(&mut self) -> (String, String) {
        let (name, email) = match &self.profile_draft_baseline {
            Some(profile) => (profile.name.clone(), profile.email.clone()),
            None => (String::new(), String::new()),
        };
        self.profile_draft_name.clone_from(&name);
        self.profile_draft_email.clone_from(&email);
        self.profile_draft_avatar_color_index = None;
        self.profile_account_dropdown_open = false;
        (name, email)
    }

    /// Toggle the account dropdown inside the Manage Account popup.
    pub fn toggle_profile_account_dropdown(&mut self) {
        self.profile_account_dropdown_open = !self.profile_account_dropdown_open;
    }

    /// The saved preset matching the current repository identity, if
    /// the caller passes the profile list to compare against.
    pub fn matching_profile<'a>(
        identity: &GitIdentity,
        profiles: &'a [IdentityProfile],
    ) -> Option<&'a IdentityProfile> {
        let current = identity.as_profile()?;
        profiles.iter().find(|profile| **profile == current)
    }
}

/// Full application state (Elm-style model).
#[derive(Debug)]
pub struct AppState {
    /// Absolute path of the repository workdir.
    pub repo_path: PathBuf,
    /// All repositories known to the multi-repository sidebar, in
    /// display order (canonical workdir paths). Persisted across runs;
    /// only the active repository is polled.
    pub repositories: Vec<PathBuf>,
    /// Canonical path of the repository shown in the sidebar as active.
    /// `None` only when the list is empty.
    pub active_repository: Option<PathBuf>,
    /// Which right-hand panel is open (repositories rail or Remote).
    /// A single enum keeps the two panels mutually exclusive.
    pub right_panel: RightPanel,
    /// Remote panel model.
    pub remote: RemoteState,
    /// Set when a sidebar drag drop lands, so the mouse-up that ends
    /// the drag cannot also trigger the avatar click switch. Cleared
    /// on the next avatar mouse-down (a genuine new click gesture).
    pub suppress_repo_avatar_click: bool,
    /// Last repository load failure (not a repo, bare repo, unreadable).
    /// Shown as an empty state instead of repeated error toasts; cleared
    /// by the next successful status load.
    pub repo_error: Option<String>,
    /// Latest repository snapshot (HEAD kind, merge state, signing
    /// config) driving banners; `None` until the first successful load.
    pub repo_info: Option<RepoInfo>,
    /// Default diff mode for newly opened tabs (last mode chosen in a
    /// tab's segmented control).
    pub diff_mode: DiffMode,
    /// Whether the next commit gets a `Signed-off-by:` trailer.
    pub sign_off: bool,
    /// Per-commit signing choice: `Some(true/false)` overrides config,
    /// `None` follows `commit.gpgsign`.
    pub sign_commit: Option<bool>,
    /// Whether the commit panel is in amend mode (next commit replaces
    /// HEAD, keeping its author and parents).
    pub amending: bool,
    /// Whether the configured commit template was already applied (or
    /// found absent) for this repository session.
    pub template_prefilled: bool,
    /// Commit title (single line, required).
    pub commit_title: String,
    /// Commit body text (optional, multi-line). Kept as a plain string
    /// until the multi-line editor widget lands; the commit panel binds
    /// its single-line title field to `commit_title` in the meantime.
    pub commit_body: String,
    /// Current change list.
    pub files: Vec<FileStatus>,
    /// Open diff tabs.
    pub tabs: Vec<DiffTab>,
    /// Index into `tabs` of the visible tab.
    pub active_tab: Option<usize>,
    /// Diff cache: repo-relative path -> parsed diff lines.
    pub diff_cache: HashMap<PathBuf, Vec<DiffLine>>,
    /// Floating toast notification near the bottom edge. `None` means no
    /// notification is shown.
    pub toast: Option<Toast>,
    /// Sequence counter for toast expiry timers.
    pub toast_seq: u64,
    /// Commit history (newest first), loaded with an explicit limit.
    pub history: Vec<CommitSummary>,
    /// How many commits the next history load requests.
    pub history_limit: usize,
    /// Cached historic commit details by full commit id.
    pub history_cache: HashMap<String, HistoricCommitView>,
    /// Open historic commits, each shown as a tab in the right pane.
    /// Empty with `active_history_tab == None` means the working-copy
    /// diff tabs are shown.
    pub history_tabs: Vec<HistoricCommitView>,
    /// Index into `history_tabs` of the visible historic commit.
    /// `None` means the working-copy diff tabs are shown.
    pub active_history_tab: Option<usize>,
    /// True while a background git task is running.
    pub busy: bool,
    /// Sequence counter for delayed working-indicator timers. Every busy
    /// start bumps it so a stale timer cannot show the indicator after the
    /// operation already finished.
    pub busy_seq: u64,
    /// Whether the delayed working indicator is currently visible. Set only
    /// when a busy operation outlasts `WORKING_DELAY`, cleared with `busy`.
    pub working_visible: bool,
    /// Current animation frame of the working indicator spinner.
    pub spinner_frame: usize,
    /// Whether the commit options menu (secondary actions under the
    /// split Commit button) is expanded.
    pub commit_options_open: bool,
    /// Open state of the history right-click context menu. `None` hides it.
    pub history_context_menu: Option<HistoryContextMenu>,
    /// Open state of the repository right-click menu. `None` hides it.
    pub repo_context_menu: Option<RepositoryContextMenu>,
    /// Last cursor position seen over a history row. Used to place the
    /// context menu next to the mouse.
    pub last_cursor: Option<Point<Pixels>>,
    /// Whether the cursor currently hovers the open context menu.
    pub menu_hovered: bool,
    /// Sequence counter for delayed menu-close timers after hover ends.
    /// Every hover enter/leave bumps it so stale timers cannot close a
    /// re-hovered menu.
    pub menu_close_seq: u64,
    /// Branch name typed into the history context menu.
    pub new_branch_name: String,
    /// Manual refresh forces open tabs to reload even when their on-disk
    /// fingerprint looks unchanged. Set by `RefreshStatus`, consumed by the
    /// next `StatusLoaded` so automatic polls stay cheap and quiet.
    pub force_tab_refresh: bool,
    /// Cached aggregate change statistics shown in the Changes info tooltip.
    /// Computed lazily on hover so polls and renders stay cheap; cleared
    /// when the file list changes.
    pub changes_stats: Option<ChangesStats>,
    /// True while a background statistics computation is running.
    pub changes_stats_loading: bool,
    /// Last statistics failure, shown in the tooltip until the next hover.
    pub changes_stats_error: Option<String>,
    /// Cursor position the Changes statistics card is anchored to: the
    /// last position seen over the `i` button before the card opened.
    /// `None` until the button is hovered or clicked.
    pub changes_stats_anchor: Option<Point<Pixels>>,
    /// Whether the Changes statistics card overlay is visible.
    pub changes_stats_visible: bool,
    /// Whether the visible statistics card is pinned by a click on the
    /// `i` button. A pinned card stays open after the hover ends; a
    /// second click closes it outright.
    pub changes_stats_pinned: bool,
    /// Whether the cursor currently hovers the `i` button.
    pub changes_stats_button_hovered: bool,
    /// Whether the cursor currently hovers the statistics card itself.
    pub changes_stats_card_hovered: bool,
    /// Sequence counter for delayed statistics-card open/close timers.
    /// Every hover enter/leave and pin change bumps it so stale timers
    /// cannot open or close the card.
    pub changes_stats_hover_seq: u64,
    /// Whether the stash message editor (opened via the `>` button next to
    /// `Stash changes`) is visible.
    pub stash_editor_open: bool,
    /// Custom stash message typed into the stash editor. Empty means the
    /// git-standard WIP message is generated on confirm.
    pub stash_message: String,
    /// Whether stashing also stashes untracked files.
    pub stash_include_untracked: bool,
    /// Whether the stash list (opened via the `>` button next to
    /// `Pop stash`) is visible.
    pub stash_list_open: bool,
    /// True while the stash list loads in the background.
    pub stash_list_loading: bool,
    /// Cached stash entries shown in the stash list overlay.
    pub stash_list: Vec<StashEntry>,
}

impl AppState {
    pub fn new(repo_path: PathBuf) -> Self {
        let active_repository = Some(repo_path.clone());
        Self {
            repo_path,
            repositories: Vec::new(),
            active_repository,
            right_panel: RightPanel::None,
            remote: RemoteState::default(),
            suppress_repo_avatar_click: false,
            repo_error: None,
            repo_info: None,
            diff_mode: DiffMode::Combined,
            sign_off: false,
            sign_commit: None,
            amending: false,
            template_prefilled: false,
            commit_title: String::new(),
            commit_body: String::new(),
            files: Vec::new(),
            tabs: Vec::new(),
            active_tab: None,
            diff_cache: HashMap::new(),
            toast: None,
            toast_seq: 0,
            history: Vec::new(),
            history_limit: crate::git::history::INITIAL_HISTORY_LIMIT,
            history_cache: HashMap::new(),
            history_tabs: Vec::new(),
            active_history_tab: None,
            busy: false,
            busy_seq: 0,
            working_visible: false,
            spinner_frame: 0,
            commit_options_open: false,
            history_context_menu: None,
            repo_context_menu: None,
            last_cursor: None,
            menu_hovered: false,
            menu_close_seq: 0,
            new_branch_name: String::new(),
            force_tab_refresh: false,
            changes_stats: None,
            changes_stats_loading: false,
            changes_stats_error: None,
            changes_stats_anchor: None,
            changes_stats_visible: false,
            changes_stats_pinned: false,
            changes_stats_button_hovered: false,
            changes_stats_card_hovered: false,
            changes_stats_hover_seq: 0,
            stash_editor_open: false,
            stash_message: String::new(),
            stash_include_untracked: true,
            stash_list_open: false,
            stash_list_loading: false,
            stash_list: Vec::new(),
        }
    }

    /// Whether the repositories sidebar (right-hand rail) is visible.
    pub fn repo_sidebar_open(&self) -> bool {
        self.right_panel == RightPanel::Repositories
    }

    /// Whether the Remote panel is visible.
    pub fn remote_open(&self) -> bool {
        self.right_panel == RightPanel::Remote
    }

    /// Open `panel`, or close it when it is already open. Opening one
    /// panel always closes the other (the enum has no both-open state).
    pub fn toggle_right_panel(&mut self, panel: RightPanel) {
        self.right_panel = if self.right_panel == panel {
            RightPanel::None
        } else {
            panel
        };
    }

    /// Toggle visibility of the repositories sidebar.
    pub fn toggle_repo_sidebar(&mut self) {
        self.toggle_right_panel(RightPanel::Repositories);
    }

    /// Toggle visibility of the Remote panel.
    pub fn toggle_remote_sidebar(&mut self) {
        self.toggle_right_panel(RightPanel::Remote);
    }

    /// Add a repository to the sidebar list (canonical workdir path,
    /// already deduplication-checked by the caller via this method).
    /// Returns true when the entry is new. Adding also marks the
    /// repository active in the list model; the view layer performs
    /// the session switch itself.
    pub fn add_repository(&mut self, repo_path: PathBuf) -> bool {
        let is_new = !self.repositories.contains(&repo_path);
        if is_new {
            self.repositories.push(repo_path.clone());
        }
        self.active_repository = Some(repo_path);
        is_new
    }

    /// Remove a repository from the sidebar list. Files on disk are
    /// never touched. When the removed repository was active, the
    /// entry taking its place (else the previous entry, else `None`)
    /// becomes active and is returned so the view can switch to it;
    /// otherwise returns `None`.
    pub fn remove_repository(&mut self, repo_path: &Path) -> Option<PathBuf> {
        let index = self
            .repositories
            .iter()
            .position(|repo| repo == repo_path)?;
        self.repositories.remove(index);
        if self.active_repository.as_deref() == Some(repo_path) {
            let fallback = self
                .repositories
                .get(index)
                .or_else(|| self.repositories.last())
                .cloned();
            self.active_repository = fallback.clone();
            fallback
        } else {
            None
        }
    }

    /// Move the repository at `from` so it lands at original index
    /// `to` (sidebar drag-and-drop). Removing first and then inserting
    /// at the target's original index puts the dragged entry just past
    /// the target when dragging down, and just before it when dragging
    /// up, so adjacent items swap either way. Returns false (no-op)
    /// for identity and out-of-range moves.
    pub fn move_repository(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.repositories.len() || to >= self.repositories.len() {
            return false;
        }
        let repo = self.repositories.remove(from);
        let insert_at = to.min(self.repositories.len());
        self.repositories.insert(insert_at, repo);
        true
    }

    /// Replace the listed repository at `old` with `new`, keeping its
    /// display position (sidebar menu path edit). When the replaced
    /// entry is the active one, `active_repository` follows it; the
    /// showing session path (`repo_path`) is left to the view layer,
    /// which reloads the session when the showing repository moved.
    /// Returns false when `old` is not listed.
    pub fn replace_repository_path(&mut self, old: &Path, new: PathBuf) -> bool {
        let Some(index) = self.repositories.iter().position(|repo| repo == old) else {
            return false;
        };
        self.repositories[index] = new.clone();
        if self.active_repository.as_deref() == Some(old) {
            self.active_repository = Some(new);
        }
        true
    }

    /// Whether switching to another repository would discard unsaved
    /// work: a dirty inline diff tab or a typed commit draft. Staged
    /// changes live in the repository index and are never affected.
    pub fn has_unsaved_work(&self) -> bool {
        self.tabs.iter().any(|tab| tab.is_dirty())
            || !self.commit_title.trim().is_empty()
            || !self.commit_body.trim().is_empty()
    }

    /// Show a toast and return its sequence number for the expiry timer.
    pub fn set_toast(&mut self, text: String, kind: ToastKind) -> u64 {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        let seq = self.toast_seq;
        self.toast = Some(Toast { text, kind, seq });
        seq
    }

    /// Hide any visible toast immediately.
    pub fn clear_toast(&mut self) {
        self.toast = None;
    }

    /// Hide the toast when its expiry timer fires. Returns true when the
    /// timer belongs to the visible toast; stale timers are ignored.
    pub fn dismiss_expired(&mut self, seq: u64) -> bool {
        let current = self.toast.as_ref().is_some_and(|toast| toast.seq == seq);
        if current {
            self.toast = None;
        }
        current
    }

    /// Mark the start of a background operation and return the timer seq.
    ///
    /// The working indicator stays hidden until the matching delayed timer
    /// fires, so fast operations never flash it.
    pub fn mark_busy(&mut self) -> u64 {
        self.busy = true;
        self.working_visible = false;
        self.busy_seq = self.busy_seq.wrapping_add(1);
        self.busy_seq
    }

    /// Mark the end of a background operation, hiding the indicator.
    pub fn clear_busy(&mut self) {
        self.busy = false;
        self.working_visible = false;
    }

    /// Reveal the delayed working indicator when its timer fires. Returns
    /// true when the timer belongs to the current busy operation; stale
    /// timers after a fast finish are ignored.
    pub fn show_working_if_current(&mut self, seq: u64) -> bool {
        if self.busy && seq == self.busy_seq {
            self.working_visible = true;
            true
        } else {
            false
        }
    }

    /// Advance the working indicator spinner by one frame.
    pub fn advance_spinner(&mut self) {
        self.spinner_frame = self.spinner_frame.wrapping_add(1);
    }

    /// Number of files with staged changes.
    pub fn staged_count(&self) -> usize {
        self.files.iter().filter(|f| f.staged).count()
    }

    /// Whether any file has unresolved conflicts (blocks committing).
    pub fn has_conflicts(&self) -> bool {
        self.files.iter().any(|f| f.conflicted)
    }

    /// Effective signing decision for the next commit: explicit toggle
    /// wins, otherwise `commit.gpgsign` from the repo snapshot.
    pub fn effective_sign(&self) -> Option<bool> {
        self.sign_commit
            .or_else(|| self.repo_info.as_ref().map(|info| info.signing_configured))
    }

    /// Whether the commit button should be enabled.
    ///
    /// Amend may keep the HEAD message with empty editors and needs no
    /// staged changes beyond an optional tree update, so it only
    /// requires a non-busy, conflict-free state.
    pub fn can_commit(&self) -> bool {
        if self.busy || self.has_conflicts() {
            return false;
        }
        if self.amending {
            return true;
        }
        !self.commit_title.trim().is_empty() && self.staged_count() > 0
    }

    /// Find the tab index showing `path`, if any.
    pub fn find_tab(&self, path: &PathBuf) -> Option<usize> {
        self.tabs.iter().position(|t| &t.path == path)
    }

    /// Find the history tab index showing commit `oid`, if any.
    pub fn find_history_tab(&self, oid: &str) -> Option<usize> {
        self.history_tabs.iter().position(|t| t.oid() == oid)
    }

    /// Currently visible historic commit, if the right pane shows history.
    pub fn active_history(&self) -> Option<&HistoricCommitView> {
        self.active_history_tab
            .and_then(|i| self.history_tabs.get(i))
    }

    /// Currently visible historic commit, mutably.
    pub fn active_history_mut(&mut self) -> Option<&mut HistoricCommitView> {
        match self.active_history_tab {
            Some(i) => self.history_tabs.get_mut(i),
            None => None,
        }
    }

    /// Commit id of the visible historic commit, if any.
    pub fn active_history_oid(&self) -> Option<&str> {
        self.active_history().map(HistoricCommitView::oid)
    }

    /// Show the working-copy diff tabs, keeping history tabs open.
    pub fn show_working_copy(&mut self) {
        self.active_history_tab = None;
    }

    /// Close the history tab at `index`, fixing the active tab.
    pub fn close_history_tab(&mut self, index: usize) {
        if index >= self.history_tabs.len() {
            return;
        }
        self.history_tabs.remove(index);
        self.active_history_tab = match self.active_history_tab {
            Some(active) if active == index => {
                if self.history_tabs.is_empty() {
                    None
                } else {
                    Some(index.min(self.history_tabs.len().saturating_sub(1)))
                }
            }
            Some(active) if active > index => Some(active.saturating_sub(1)),
            other => other,
        };
    }

    /// Drop cached diffs for paths that no longer exist in the file list,
    /// keeping the cache small and fresh.
    pub fn prune_cache(&mut self) {
        self.diff_cache
            .retain(|path, _| self.files.iter().any(|f| &f.path == path));
    }

    /// Drop cached change statistics so the next hover recomputes them.
    pub fn invalidate_changes_stats(&mut self) {
        self.changes_stats = None;
        self.changes_stats_error = None;
    }

    /// Whether the cursor hovers the `i` button or the statistics card.
    pub fn changes_stats_hovered(&self) -> bool {
        self.changes_stats_button_hovered || self.changes_stats_card_hovered
    }

    /// Mark the `i` button hovered at `position`; returns the hover
    /// sequence for the delayed-open timer. While the card is hidden the
    /// position becomes its anchor; an already visible card stays put.
    pub fn hover_changes_stats_button(&mut self, position: Point<Pixels>) -> u64 {
        self.changes_stats_button_hovered = true;
        if !self.changes_stats_visible {
            self.changes_stats_anchor = Some(position);
        }
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
        self.changes_stats_hover_seq
    }

    /// Track the cursor over the `i` button before the card opens, so
    /// the card anchors where the hover delay elapsed. Ignored while
    /// visible (the card is anchored, it does not follow the cursor).
    pub fn move_changes_stats_anchor(&mut self, position: Point<Pixels>) {
        if !self.changes_stats_visible {
            self.changes_stats_anchor = Some(position);
        }
    }

    /// Mark the `i` button unhovered; returns the hover sequence for
    /// the delayed-close timer.
    pub fn unhover_changes_stats_button(&mut self) -> u64 {
        self.changes_stats_button_hovered = false;
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
        self.changes_stats_hover_seq
    }

    /// Mark the statistics card hovered, cancelling pending timers.
    pub fn hover_changes_stats_card(&mut self) -> u64 {
        self.changes_stats_card_hovered = true;
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
        self.changes_stats_hover_seq
    }

    /// Mark the statistics card unhovered; returns the hover sequence
    /// for the delayed-close timer.
    pub fn unhover_changes_stats_card(&mut self) -> u64 {
        self.changes_stats_card_hovered = false;
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
        self.changes_stats_hover_seq
    }

    /// Show the statistics card anchored at `position` (hover-open).
    pub fn show_changes_stats(&mut self, position: Point<Pixels>) {
        self.changes_stats_anchor = Some(position);
        self.changes_stats_visible = true;
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
    }

    /// Pin the statistics card open by a click on the `i` button. An
    /// already visible card keeps its hover anchor.
    pub fn pin_changes_stats(&mut self, position: Point<Pixels>) {
        if !self.changes_stats_visible {
            self.changes_stats_anchor = Some(position);
        }
        self.changes_stats_visible = true;
        self.changes_stats_pinned = true;
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
    }

    /// Remove the click pin and hide the card at once, even while the
    /// button is hovered (the second click toggles it closed). Hover
    /// opening only retriggers on a fresh hover enter, so the card
    /// stays closed until the cursor leaves and re-enters the button.
    pub fn unpin_changes_stats(&mut self) {
        self.changes_stats_pinned = false;
        self.changes_stats_visible = false;
        self.changes_stats_card_hovered = false;
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
    }

    /// Hide the statistics card when the hover ends. A pinned or
    /// still-hovered card is left untouched.
    pub fn expire_changes_stats(&mut self) {
        if !self.changes_stats_pinned && !self.changes_stats_hovered() {
            self.changes_stats_visible = false;
            self.changes_stats_pinned = false;
        }
    }

    /// Hide the statistics card and reset its hover/pin state (Escape,
    /// repository switch).
    pub fn hide_changes_stats(&mut self) {
        self.changes_stats_visible = false;
        self.changes_stats_pinned = false;
        self.changes_stats_button_hovered = false;
        self.changes_stats_card_hovered = false;
        self.changes_stats_hover_seq = self.changes_stats_hover_seq.wrapping_add(1);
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

    // -- Milestone 3 action transitions -------------------------------------
    //
    // Pure state transitions for the mutating actions, mirroring the
    // master update branches. The GPUI view layer adds the effects
    // (background tasks, busy timing, clipboard) around them.

    /// Toggle the commit-options (secondary actions) menu.
    pub fn toggle_commit_options(&mut self) {
        self.commit_options_open = !self.commit_options_open;
    }

    /// Close the commit-options menu.
    pub fn close_commit_options(&mut self) {
        self.commit_options_open = false;
    }

    /// Open the stash message editor (closing the commit-options menu).
    pub fn open_stash_editor(&mut self) {
        self.commit_options_open = false;
        self.stash_editor_open = true;
    }

    /// Close the stash message editor.
    pub fn close_stash_editor(&mut self) {
        self.stash_editor_open = false;
    }

    pub fn set_stash_message(&mut self, message: String) {
        self.stash_message = message;
    }

    pub fn toggle_stash_include_untracked(&mut self) {
        self.stash_include_untracked = !self.stash_include_untracked;
    }

    /// Open the stash list and mark its reload as running.
    pub fn open_stash_list(&mut self) {
        self.commit_options_open = false;
        self.stash_list_open = true;
        self.stash_list_loading = true;
        self.clear_toast();
    }

    /// Close the stash list, dropping any pending drop confirmation.
    pub fn close_stash_list(&mut self) {
        self.stash_list_open = false;
        self.stash_list_loading = false;
        self.clear_toast();
    }

    /// Apply a finished stash-list load. Errors are returned for the
    /// caller to surface as a toast.
    pub fn apply_stash_list_loaded(
        &mut self,
        result: Result<Vec<StashEntry>, String>,
    ) -> Result<(), String> {
        self.stash_list_loading = false;
        match result {
            Ok(entries) => {
                self.stash_list = entries;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Open the history context menu at `position`.
    pub fn open_history_menu(&mut self, oid: String, position: Point<Pixels>) {
        self.history_context_menu = Some(HistoryContextMenu { oid, position });
        self.menu_hovered = false;
        // Invalidate any pending delayed-close timer.
        self.menu_close_seq = self.menu_close_seq.wrapping_add(1);
    }

    /// Open the repository context menu for `repo` at `position`.
    pub fn open_repository_menu(&mut self, repo: PathBuf, position: Point<Pixels>) {
        self.repo_context_menu = Some(RepositoryContextMenu { repo, position });
    }

    /// Close the repository context menu.
    pub fn close_repository_menu(&mut self) {
        self.repo_context_menu = None;
    }

    /// Close the history context menu (action-style close).
    pub fn close_history_menu(&mut self) {
        self.history_context_menu = None;
        self.menu_hovered = false;
        self.menu_close_seq = self.menu_close_seq.wrapping_add(1);
    }

    /// Close every overlay (Escape / menu backdrop semantics, master
    /// `HistoryContextMenuClosed`): menu, stash editor and list, plus
    /// the pending reset, branch name and toast.
    pub fn close_overlays_escape(&mut self) {
        // The repository menu is the topmost layer: Escape closes it
        // before anything underneath.
        if self.repo_context_menu.is_some() {
            self.repo_context_menu = None;
            return;
        }
        // The account dropdown inside the Manage Account popup is the
        // topmost Remote layer: Escape closes it before the modal.
        if self.remote.profile_account_dropdown_open {
            self.remote.profile_account_dropdown_open = false;
            return;
        }
        // Remote popups close one layer at a time: a settings modal
        // first (discarding any remote form it hosts), then a dropdown.
        if self.remote.remote_settings_open || self.remote.profile_settings_open {
            self.remote.remote_settings_open = false;
            self.remote.profile_settings_open = false;
            self.remote.form = RemoteForm::None;
            return;
        }
        if self.remote.remote_dropdown_open || self.remote.profile_dropdown_open {
            self.remote.remote_dropdown_open = false;
            self.remote.profile_dropdown_open = false;
            return;
        }
        self.hide_changes_stats();
        self.history_context_menu = None;
        self.menu_hovered = false;
        self.menu_close_seq = self.menu_close_seq.wrapping_add(1);
        self.new_branch_name.clear();
        self.stash_editor_open = false;
        self.stash_list_open = false;
        self.stash_list_loading = false;
        // Escape also abandons an open Remote inline form (including a
        // credential prompt); session credentials stay untouched.
        self.remote.form = RemoteForm::None;
        self.remote.pending_op = None;
        self.clear_toast();
    }

    /// Mark the context menu hovered, cancelling any pending close.
    pub fn hover_history_menu(&mut self) {
        self.menu_hovered = true;
        self.menu_close_seq = self.menu_close_seq.wrapping_add(1);
    }

    /// Mark the context menu unhovered; returns the close-timer seq.
    pub fn unhover_history_menu(&mut self) -> u64 {
        self.menu_hovered = false;
        self.menu_close_seq = self.menu_close_seq.wrapping_add(1);
        self.menu_close_seq
    }

    /// Close the context menu after its hover-delay expired (the caller
    /// checks the seq guard with `should_close_menu` first).
    pub fn expire_history_menu(&mut self) {
        self.history_context_menu = None;
        self.new_branch_name.clear();
        self.clear_toast();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AppState, DiffTab, HistoricCommitView, RemoteState, RightPanel, RowKey, ToastKind,
        identity_initials, move_remote, reorder_remotes, repository_color_index,
        repository_initials, validate_repository_initials,
    };
    use crate::git::{CommitDetails, CommitSummary, GitIdentity, IdentityProfile, RemoteInfo};
    use std::path::{Path, PathBuf};

    fn tab_with_lines(count: usize) -> DiffTab {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = (0..count).map(|n| format!("line {n}")).collect();
        tab
    }

    fn historic_view(id: &str, short_id: &str, title: &str) -> HistoricCommitView {
        HistoricCommitView::new(CommitDetails {
            summary: CommitSummary {
                id: id.to_string(),
                short_id: short_id.to_string(),
                title: title.to_string(),
                body: String::new(),
                author: "author".to_string(),
                timestamp: 0,
            },
            files: Vec::new(),
        })
    }

    #[test]
    fn stale_toast_timer_does_not_clear_successor() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let first = state.set_toast("First".to_string(), ToastKind::Success);
        let second = state.set_toast("Second".to_string(), ToastKind::Error);
        assert_ne!(first, second);
        assert!(!state.dismiss_expired(first));
        assert!(state.toast.is_some());
        assert!(state.dismiss_expired(second));
        assert!(state.toast.is_none());
    }

    #[test]
    fn neighbor_keys_skip_absorbed_lines() {
        let mut tab = tab_with_lines(3);
        tab.absorb_base(1);
        assert_eq!(tab.prev_key(RowKey::Base(2)), Some(RowKey::Base(0)));
        assert_eq!(tab.next_key(RowKey::Base(0)), Some(RowKey::Base(2)));
        assert_eq!(tab.prev_key(RowKey::Base(0)), None);
    }

    #[test]
    fn neighbor_keys_walk_through_inserted_lines() {
        let mut tab = tab_with_lines(2);
        let first = tab.insert_extra_at(1, 0, "a".to_string());
        let second = tab.insert_extra_at(1, 1, "b".to_string());
        let extra_first = RowKey::Extra {
            anchor: 1,
            id: first,
        };
        let extra_second = RowKey::Extra {
            anchor: 1,
            id: second,
        };
        assert_eq!(tab.prev_key(extra_first), Some(RowKey::Base(0)));
        assert_eq!(tab.next_key(extra_first), Some(extra_second));
        assert_eq!(tab.next_key(extra_second), Some(RowKey::Base(1)));
        assert_eq!(tab.prev_key(RowKey::Base(1)), Some(extra_second));
    }

    #[test]
    fn removing_last_extra_clears_anchor_and_dirty_flag() {
        let mut tab = tab_with_lines(1);
        assert!(!tab.is_dirty());
        let id = tab.insert_extra_at(1, 0, "new".to_string());
        assert!(tab.is_dirty());
        assert_eq!(tab.row_text(RowKey::Extra { anchor: 1, id }), "new");
        tab.remove_extra(1, id);
        assert!(!tab.inserted_before.contains_key(&1));
        assert!(!tab.is_dirty());
    }

    #[test]
    fn sync_row_drops_override_matching_base() {
        let mut tab = tab_with_lines(2);
        tab.set_row_text(RowKey::Base(0), "changed");
        tab.sync_row(RowKey::Base(0));
        assert!(tab.is_dirty());
        tab.set_row_text(RowKey::Base(0), "line 0");
        tab.sync_row(RowKey::Base(0));
        assert!(!tab.is_dirty());
    }

    #[test]
    fn sync_row_ignores_crlf_ending_when_comparing() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["line 0\r".to_string()];
        tab.set_row_text(RowKey::Base(0), "line 0");
        tab.sync_row(RowKey::Base(0));
        assert!(!tab.is_dirty());
        tab.set_row_text(RowKey::Base(0), "edited");
        tab.sync_row(RowKey::Base(0));
        assert!(tab.is_dirty());
    }

    #[test]
    fn empty_file_with_empty_diff_is_editable() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = Vec::new();
        tab.diff_lines = Vec::new();
        tab.diff_loaded = true;
        tab.content_loaded = true;
        assert!(tab.can_edit_inline());
    }

    #[test]
    fn history_tabs_find_and_activate_by_oid() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state
            .history_tabs
            .push(historic_view("aaa", "aaa", "First"));
        state
            .history_tabs
            .push(historic_view("bbb", "bbb", "Second"));
        assert_eq!(state.find_history_tab("bbb"), Some(1));
        assert_eq!(state.find_history_tab("missing"), None);
        state.active_history_tab = Some(1);
        assert_eq!(state.active_history_oid(), Some("bbb"));
        state.show_working_copy();
        assert_eq!(state.active_history_tab, None);
        assert_eq!(state.history_tabs.len(), 2);
    }

    #[test]
    fn close_history_tab_keeps_neighbor_active() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state
            .history_tabs
            .push(historic_view("aaa", "aaa", "First"));
        state
            .history_tabs
            .push(historic_view("bbb", "bbb", "Second"));
        state
            .history_tabs
            .push(historic_view("ccc", "ccc", "Third"));
        state.active_history_tab = Some(1);
        state.close_history_tab(1);
        assert_eq!(state.history_tabs.len(), 2);
        assert_eq!(state.active_history_tab, Some(1));
        assert_eq!(state.active_history_oid(), Some("ccc"));
        state.close_history_tab(1);
        assert_eq!(state.active_history_tab, Some(0));
        state.close_history_tab(0);
        assert_eq!(state.active_history_tab, None);
        assert!(state.history_tabs.is_empty());
    }

    #[test]
    fn close_history_tab_before_active_shifts_index() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state
            .history_tabs
            .push(historic_view("aaa", "aaa", "First"));
        state
            .history_tabs
            .push(historic_view("bbb", "bbb", "Second"));
        state.active_history_tab = Some(1);
        state.close_history_tab(0);
        assert_eq!(state.active_history_tab, Some(0));
        assert_eq!(state.active_history_oid(), Some("bbb"));
    }

    #[test]
    fn history_tab_title_truncates_long_titles() {
        let view = historic_view("aaa", "abcdef12", "Short title");
        assert_eq!(view.tab_title(), "abcdef12 Short title");
        let long = "x".repeat(40);
        let view = historic_view("bbb", "12345678", &long);
        let expected: String = "x".repeat(24);
        assert_eq!(view.tab_title(), format!("12345678 {expected}"));
    }

    #[test]
    fn disk_snapshot_detects_external_change() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(dir.path().join("demo.txt"), "one\n").expect("write must work");
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        // No snapshot yet: counts as changed so the first poll reloads.
        assert!(tab.disk_changed(dir.path()));
        tab.snapshot_disk_state(dir.path());
        assert!(!tab.disk_changed(dir.path()));
        // External edit with different size is detected even when the
        // filesystem mtime granularity is coarse.
        std::fs::write(dir.path().join("demo.txt"), "one\ntwo\n").expect("write must work");
        assert!(tab.disk_changed(dir.path()));
        tab.snapshot_disk_state(dir.path());
        assert!(!tab.disk_changed(dir.path()));
    }

    #[test]
    fn disk_snapshot_treats_missing_file_as_changed() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        std::fs::write(dir.path().join("demo.txt"), "one\n").expect("write must work");
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.snapshot_disk_state(dir.path());
        assert!(!tab.disk_changed(dir.path()));
        std::fs::remove_file(dir.path().join("demo.txt")).expect("remove must work");
        assert!(tab.disk_changed(dir.path()));
    }

    #[test]
    fn busy_indicator_stays_hidden_until_delay_expires() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let seq = state.mark_busy();
        assert!(state.busy);
        assert!(!state.working_visible);
        assert!(state.show_working_if_current(seq));
        assert!(state.working_visible);
    }

    #[test]
    fn stale_busy_timer_never_shows_indicator() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let first = state.mark_busy();
        let second = state.mark_busy();
        assert_ne!(first, second);
        assert!(!state.show_working_if_current(first));
        assert!(!state.working_visible);
        assert!(state.show_working_if_current(second));
        assert!(state.working_visible);
    }

    #[test]
    fn fast_finish_hides_indicator_before_delay() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        let seq = state.mark_busy();
        state.clear_busy();
        assert!(!state.busy);
        assert!(!state.show_working_if_current(seq));
        assert!(!state.working_visible);
    }

    #[test]
    fn spinner_frame_wraps_without_overflow() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.spinner_frame = usize::MAX;
        state.advance_spinner();
        assert_eq!(state.spinner_frame, 0);
    }

    #[test]
    fn split_row_at_caret_inserts_extra_after_base_row() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["abcd".to_string()];
        tab.set_row_text(RowKey::Base(0), "abcd");
        let new_key = tab
            .split_row_at(RowKey::Base(0), 2)
            .expect("split must succeed");
        assert_eq!(new_key, RowKey::Extra { anchor: 1, id: 0 });
        assert_eq!(tab.row_text(RowKey::Base(0)), "ab");
        assert_eq!(tab.row_text(new_key), "cd");
        assert_eq!(tab.line_overrides.get(&0).map(String::as_str), Some("ab"));
        assert!(tab.is_dirty());
    }

    #[test]
    fn split_at_end_creates_empty_extra_row() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["ab".to_string()];
        tab.set_row_text(RowKey::Base(0), "ab");
        let new_key = tab
            .split_row_at(RowKey::Base(0), 2)
            .expect("split must succeed");
        assert_eq!(tab.row_text(RowKey::Base(0)), "ab");
        assert_eq!(tab.row_text(new_key), "");
    }

    #[test]
    fn merge_up_appends_to_previous_and_removes_row() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["one".to_string(), "two".to_string()];
        tab.set_row_text(RowKey::Base(0), "one");
        tab.set_row_text(RowKey::Base(1), "two");
        let focus = tab.merge_up(RowKey::Base(1));
        assert_eq!(focus, Some(RowKey::Base(0)));
        assert_eq!(tab.row_text(RowKey::Base(0)), "onetwo");
        assert!(!tab.row_contents.contains_key(&RowKey::Base(1)));
        assert_eq!(
            tab.row_contents.get(&RowKey::Base(0)).map(|s| s.cursor()),
            Some(3)
        );
        assert_eq!(
            tab.line_overrides.get(&0).map(String::as_str),
            Some("onetwo")
        );
    }

    #[test]
    fn merge_down_pulls_next_row_up() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["one".to_string(), "two".to_string()];
        tab.set_row_text(RowKey::Base(0), "one");
        tab.set_row_text(RowKey::Base(1), "two");
        assert!(tab.merge_down(RowKey::Base(0)));
        assert_eq!(tab.row_text(RowKey::Base(0)), "onetwo");
        assert!(!tab.row_contents.contains_key(&RowKey::Base(1)));
        assert!(!tab.merge_down(RowKey::Base(0)));
    }

    #[test]
    fn paste_into_row_splits_lines_and_focuses_last_inserted() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["hello world".to_string()];
        tab.set_row_text(RowKey::Base(0), "hello world");
        let focus = tab
            .paste_into_row(RowKey::Base(0), 5..5, "a\nb\nc")
            .expect("paste must succeed");
        assert_eq!(tab.row_text(RowKey::Base(0)), "helloa");
        assert_eq!(tab.row_text(RowKey::Extra { anchor: 1, id: 0 }), "b");
        assert_eq!(tab.row_text(RowKey::Extra { anchor: 1, id: 1 }), "c world");
        assert_eq!(focus, RowKey::Extra { anchor: 1, id: 1 });
    }

    #[test]
    fn split_beyond_inserted_cap_is_rejected() {
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["x".to_string()];
        for i in 0..crate::git::diff::MAX_DIFF_LINES {
            tab.insert_extra_at(1, i, "y".to_string());
        }
        tab.set_row_text(RowKey::Base(0), "x");
        assert!(tab.split_row_at(RowKey::Base(0), 1).is_err());
        assert_eq!(tab.row_text(RowKey::Base(0)), "x");
    }

    #[test]
    fn repository_initials_cover_naming_styles() {
        let cases = [
            ("/home/user/fgcommit", "FG"),
            ("/home/user/FGCommit", "FC"),
            ("/home/user/my-project", "MP"),
            ("/home/user/my_project", "MP"),
            ("/home/user/MyProject", "MP"),
            ("/home/user/docs", "DO"),
            ("/home/user/x", "X"),
            ("/home/user/.hidden", "HI"),
            ("/home/user/3d-engine", "DE"),
            ("/", "?"),
        ];
        for (path, expected) in cases {
            assert_eq!(
                repository_initials(PathBuf::from(path).as_path()),
                expected,
                "path {path}"
            );
        }
    }

    #[test]
    fn validate_repository_initials_rules() {
        assert_eq!(validate_repository_initials(""), Ok(None));
        assert_eq!(validate_repository_initials("   "), Ok(None));
        assert_eq!(
            validate_repository_initials(" fc "),
            Ok(Some("FC".to_string()))
        );
        assert_eq!(validate_repository_initials("x"), Ok(Some("X".to_string())));
        assert_eq!(
            validate_repository_initials("abc"),
            Ok(Some("ABC".to_string()))
        );
        assert!(validate_repository_initials("abcd").is_err());
        assert!(validate_repository_initials("a1").is_err());
        assert!(validate_repository_initials("a-").is_err());
    }

    #[test]
    fn replace_repository_path_keeps_position_and_follows_active() {
        let mut state = AppState::new(PathBuf::from("/a"));
        state.repositories = vec![
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            PathBuf::from("/c"),
        ];
        state.active_repository = Some(PathBuf::from("/b"));
        assert!(state.replace_repository_path(Path::new("/b"), PathBuf::from("/x")));
        assert_eq!(
            state.repositories,
            vec![
                PathBuf::from("/a"),
                PathBuf::from("/x"),
                PathBuf::from("/c")
            ]
        );
        assert_eq!(state.active_repository.as_deref(), Some(Path::new("/x")));
        assert!(!state.replace_repository_path(Path::new("/missing"), PathBuf::from("/y")));
    }

    #[test]
    fn repository_menu_escape_closes_top_layer_first() {
        assert_eq!(RightPanel::from_stored_str("remote"), RightPanel::Remote);
        assert_eq!(RightPanel::from_stored_str("origin"), RightPanel::Remote);
        let mut state = AppState::new(PathBuf::from("/a"));
        let position = gpui::Point::new(gpui::px(10.), gpui::px(20.));
        state.open_repository_menu(PathBuf::from("/a"), position);
        state.open_history_menu("abc123".to_string(), position);
        state.close_overlays_escape();
        assert!(state.repo_context_menu.is_none());
        assert!(state.history_context_menu.is_some());
        state.close_overlays_escape();
        assert!(state.history_context_menu.is_none());
    }

    #[test]
    fn repository_color_index_is_stable_and_path_sensitive() {
        let path = PathBuf::from("/home/user/project");
        assert_eq!(repository_color_index(&path), repository_color_index(&path));
        assert_ne!(
            repository_color_index(&path),
            repository_color_index(&PathBuf::from("/home/user/other"))
        );
    }

    #[test]
    fn identity_initials_cover_name_and_email_fallbacks() {
        assert_eq!(identity_initials(Some("Jane Doe"), None), "JD");
        assert_eq!(
            identity_initials(Some("Jane Marie Doe"), Some("jane@example.com")),
            "JM"
        );
        assert_eq!(identity_initials(Some("jane"), None), "JA");
        assert_eq!(
            identity_initials(Some("  "), Some("jane.doe@example.com")),
            "JD"
        );
        assert_eq!(identity_initials(None, Some("jd@example.com")), "JD");
        assert_eq!(identity_initials(None, None), "?");
        assert_eq!(identity_initials(Some("123 456"), Some("")), "?");
    }

    fn remote(name: &str) -> RemoteInfo {
        RemoteInfo {
            name: name.to_string(),
            url: None,
            push_url: None,
        }
    }

    #[test]
    fn reorder_remotes_applies_saved_order_and_keeps_unlisted() {
        let mut remotes = vec![remote("origin"), remote("upstream"), remote("mirror")];
        reorder_remotes(
            &mut remotes,
            &[
                "mirror".to_string(),
                "stale".to_string(),
                "origin".to_string(),
            ],
        );
        let names: Vec<&str> = remotes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["mirror", "origin", "upstream"]);
        // Empty order leaves the incoming order untouched.
        reorder_remotes(&mut remotes, &[]);
        let names: Vec<&str> = remotes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["mirror", "origin", "upstream"]);
    }

    #[test]
    fn move_remote_swaps_adjacent_and_rejects_out_of_range() {
        let mut remotes = vec![remote("a"), remote("b"), remote("c")];
        assert!(move_remote(&mut remotes, 2, 1));
        assert_eq!(
            remotes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "c", "b"]
        );
        assert!(move_remote(&mut remotes, 0, 1));
        assert_eq!(
            remotes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["c", "a", "b"]
        );
        assert!(!move_remote(&mut remotes, 0, 0));
        assert!(!move_remote(&mut remotes, 0, 3));
        assert!(!move_remote(&mut remotes, 3, 0));
    }

    #[test]
    fn remote_dropdowns_are_mutually_exclusive() {
        let mut remote = RemoteState::default();
        remote.toggle_remote_dropdown();
        assert!(remote.remote_dropdown_open);
        remote.toggle_profile_dropdown();
        assert!(remote.profile_dropdown_open);
        assert!(!remote.remote_dropdown_open);
        remote.open_remote_settings();
        assert!(remote.remote_settings_open);
        assert!(!remote.profile_dropdown_open);
        remote.close_popups();
        assert!(!remote.remote_settings_open);
    }

    #[test]
    fn matching_profile_finds_saved_current_identity() {
        let identity = GitIdentity {
            name: Some("Jane Doe".to_string()),
            email: Some("jane@example.com".to_string()),
        };
        let profiles = vec![
            IdentityProfile {
                name: "John Smith".to_string(),
                email: "john@example.com".to_string(),
            },
            IdentityProfile {
                name: "Jane Doe".to_string(),
                email: "jane@example.com".to_string(),
            },
        ];
        assert_eq!(
            RemoteState::matching_profile(&identity, &profiles),
            Some(&profiles[1])
        );
        let other = GitIdentity {
            name: Some("Nobody".to_string()),
            email: Some("nobody@example.com".to_string()),
        };
        assert_eq!(RemoteState::matching_profile(&other, &profiles), None);
    }

    #[test]
    fn profile_draft_dirty_tracks_edits_against_baseline() {
        let jane = IdentityProfile {
            name: "Jane Doe".to_string(),
            email: "jane@example.com".to_string(),
        };
        let mut remote = RemoteState::default();
        remote.begin_profile_draft(Some(jane.clone()), Some(jane), false);
        assert!(!remote.profile_draft_dirty());

        remote.profile_draft_name = "Janet Doe".to_string();
        assert!(remote.profile_draft_dirty());
        remote.profile_draft_name = "Jane Doe".to_string();
        assert!(!remote.profile_draft_dirty());

        // Whitespace-only differences are trimmed away, like validation.
        remote.profile_draft_email = "  jane@example.com  ".to_string();
        assert!(!remote.profile_draft_dirty());
        remote.profile_draft_email = "other@example.com".to_string();
        assert!(remote.profile_draft_dirty());
    }

    #[test]
    fn profile_draft_discard_restores_baseline_and_closes_dropdown() {
        let jane = IdentityProfile {
            name: "Jane Doe".to_string(),
            email: "jane@example.com".to_string(),
        };
        let mut remote = RemoteState::default();
        remote.begin_profile_draft(Some(jane.clone()), Some(jane), false);
        remote.profile_draft_name = "Changed".to_string();
        remote.profile_draft_email = "changed@example.com".to_string();
        remote.toggle_profile_account_dropdown();
        assert!(remote.profile_account_dropdown_open);

        let (name, email) = remote.discard_profile_draft();
        assert_eq!(name, "Jane Doe");
        assert_eq!(email, "jane@example.com");
        assert!(!remote.profile_draft_dirty());
        assert!(!remote.profile_account_dropdown_open);
    }

    #[test]
    fn profile_draft_new_account_baseline_is_blank_and_stays_clean() {
        let mut remote = RemoteState::default();
        remote.begin_profile_draft(
            Some(IdentityProfile {
                name: String::new(),
                email: String::new(),
            }),
            None,
            true,
        );
        assert!(!remote.profile_draft_dirty());
        remote.profile_draft_name = "New Person".to_string();
        assert!(remote.profile_draft_dirty());
        let (name, email) = remote.discard_profile_draft();
        assert_eq!((name.as_str(), email.as_str()), ("", ""));
        assert!(!remote.profile_draft_dirty());
        assert!(remote.profile_draft_baseline.is_some());
    }

    #[test]
    fn profile_draft_without_baseline_is_never_dirty() {
        let mut remote = RemoteState::default();
        remote.begin_profile_draft(None, None, false);
        assert!(!remote.profile_draft_dirty());
        remote.profile_draft_name = "Typed Anyway".to_string();
        assert!(!remote.profile_draft_dirty());
    }

    #[test]
    fn profile_draft_avatar_color_assigned_once_for_new_account_name() {
        let mut remote = RemoteState::default();
        remote.begin_profile_draft(
            Some(IdentityProfile {
                name: String::new(),
                email: String::new(),
            }),
            None,
            true,
        );
        // No name typed yet: nothing assigned.
        remote.note_profile_draft_name_typed(3);
        assert_eq!(remote.profile_draft_avatar_color_index, None);

        remote.profile_draft_name = "New Person".to_string();
        remote.note_profile_draft_name_typed(3);
        assert_eq!(remote.profile_draft_avatar_color_index, Some(3));
        // Later keystrokes keep the first color stable.
        remote.profile_draft_name = "New Person Jr".to_string();
        remote.note_profile_draft_name_typed(5);
        assert_eq!(remote.profile_draft_avatar_color_index, Some(3));

        // Discarding the new account clears the assigned color.
        remote.discard_profile_draft();
        assert_eq!(remote.profile_draft_avatar_color_index, None);

        // Existing-account drafts never get a random color.
        let jane = IdentityProfile {
            name: "Jane Doe".to_string(),
            email: "jane@example.com".to_string(),
        };
        remote.begin_profile_draft(Some(jane.clone()), Some(jane), false);
        remote.profile_draft_name = "Janet Doe".to_string();
        remote.note_profile_draft_name_typed(2);
        assert_eq!(remote.profile_draft_avatar_color_index, None);
    }

    #[test]
    fn profile_account_dropdown_toggles_and_close_popups_resets_it() {
        let mut remote = RemoteState::default();
        remote.toggle_profile_account_dropdown();
        assert!(remote.profile_account_dropdown_open);
        remote.toggle_profile_account_dropdown();
        assert!(!remote.profile_account_dropdown_open);
        remote.profile_account_dropdown_open = true;
        remote.profile_settings_open = true;
        remote.close_popups();
        assert!(!remote.profile_account_dropdown_open);
        assert!(!remote.profile_settings_open);
    }

    #[test]
    fn escape_closes_account_dropdown_before_manage_account_modal() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.remote.profile_settings_open = true;
        state.remote.profile_account_dropdown_open = true;
        state.close_overlays_escape();
        assert!(!state.remote.profile_account_dropdown_open);
        assert!(state.remote.profile_settings_open);
        state.close_overlays_escape();
        assert!(!state.remote.profile_settings_open);
    }

    #[test]
    fn add_repository_dedupes_and_marks_active() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        assert!(state.add_repository(PathBuf::from("/a")));
        assert!(!state.add_repository(PathBuf::from("/a")));
        assert_eq!(state.repositories, vec![PathBuf::from("/a")]);
        assert_eq!(state.active_repository, Some(PathBuf::from("/a")));
    }

    #[test]
    fn remove_active_repository_falls_back_to_neighbor() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.add_repository(PathBuf::from("/a"));
        state.add_repository(PathBuf::from("/b"));
        state.add_repository(PathBuf::from("/c"));
        state.active_repository = Some(PathBuf::from("/b"));
        // Removing the active middle entry activates its successor.
        assert_eq!(
            state.remove_repository(Path::new("/b")),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(state.active_repository, Some(PathBuf::from("/c")));
        // Removing a non-active entry keeps the active one.
        assert_eq!(state.remove_repository(Path::new("/a")), None);
        assert_eq!(state.active_repository, Some(PathBuf::from("/c")));
        // Removing the last entry leaves no active repository.
        assert_eq!(state.remove_repository(Path::new("/c")), None);
        assert_eq!(state.active_repository, None);
        assert!(state.repositories.is_empty());
    }

    #[test]
    fn move_repository_reorders_down_up_and_adjacent() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        for name in ["a", "b", "c", "d"] {
            state.add_repository(PathBuf::from(format!("/{name}")));
        }
        let names = |state: &AppState| {
            state
                .repositories
                .iter()
                .map(|repo| repo.display().to_string())
                .collect::<Vec<_>>()
        };
        // Dragging down lands just past the drop target.
        assert!(state.move_repository(0, 2));
        assert_eq!(names(&state), vec!["/b", "/c", "/a", "/d"]);
        // Dragging up lands just before the drop target.
        assert!(state.move_repository(3, 1));
        assert_eq!(names(&state), vec!["/b", "/d", "/c", "/a"]);
        // Adjacent items swap in either direction.
        assert!(state.move_repository(1, 2));
        assert_eq!(names(&state), vec!["/b", "/c", "/d", "/a"]);
        // Identity and out-of-range moves are no-ops.
        assert!(!state.move_repository(1, 1));
        assert!(!state.move_repository(9, 0));
        assert!(!state.move_repository(0, 9));
        assert_eq!(names(&state), vec!["/b", "/c", "/d", "/a"]);
    }

    #[test]
    fn unsaved_work_covers_dirty_tabs_and_drafts() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        assert!(!state.has_unsaved_work());
        state.commit_title = "draft".to_string();
        assert!(state.has_unsaved_work());
        state.commit_title.clear();
        state.commit_body = "body".to_string();
        assert!(state.has_unsaved_work());
        state.commit_body.clear();
        let mut tab = DiffTab::new(PathBuf::from("demo.txt"));
        tab.base_lines = vec!["one".to_string()];
        tab.insert_extra_at(1, 0, "new".to_string());
        state.tabs.push(tab);
        assert!(state.has_unsaved_work());
    }

    #[test]
    fn sidebar_toggle_flips_visibility() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        assert!(!state.repo_sidebar_open());
        state.toggle_repo_sidebar();
        assert!(state.repo_sidebar_open());
        state.toggle_repo_sidebar();
        assert!(!state.repo_sidebar_open());
    }

    #[test]
    fn right_panel_is_mutually_exclusive() {
        use super::RightPanel;
        let mut state = AppState::new(PathBuf::from("/tmp"));
        assert_eq!(state.right_panel, RightPanel::None);
        state.toggle_repo_sidebar();
        assert_eq!(state.right_panel, RightPanel::Repositories);
        // Opening Remote replaces Repositories (never both open).
        state.toggle_remote_sidebar();
        assert_eq!(state.right_panel, RightPanel::Remote);
        assert!(!state.repo_sidebar_open());
        assert!(state.remote_open());
        // Toggling the open panel closes it.
        state.toggle_remote_sidebar();
        assert_eq!(state.right_panel, RightPanel::None);
        // Direct toggle follows the same rule in the other direction.
        state.toggle_right_panel(RightPanel::Remote);
        state.toggle_right_panel(RightPanel::Repositories);
        assert_eq!(state.right_panel, RightPanel::Repositories);
        assert!(!state.remote_open());
    }

    #[test]
    fn right_panel_round_trips_stored_strings() {
        use super::RightPanel;
        for panel in [
            RightPanel::None,
            RightPanel::Repositories,
            RightPanel::Remote,
        ] {
            assert_eq!(RightPanel::from_stored_str(panel.as_str()), panel);
        }
        assert_eq!(RightPanel::from_stored_str("bogus"), RightPanel::None);
    }

    #[test]
    fn remote_reset_clears_session_credentials() {
        let mut state = AppState::new(PathBuf::from("/tmp"));
        state.remote.session_password = Some("secret".to_string());
        state.remote.session_username = Some("user".to_string());
        state.remote.selected_remote = Some("origin".to_string());
        state.remote.reset_for_repo_switch();
        assert!(state.remote.session_password.is_none());
        assert!(state.remote.session_username.is_none());
        assert!(state.remote.selected_remote.is_none());
    }
}
