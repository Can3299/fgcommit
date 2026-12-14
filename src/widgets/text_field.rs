//! Production single-line text field built directly on raw GPUI.
//!
//! Two layers:
//! - [`TextState`]: pure editing logic (text, grapheme-aware caret and
//!   selection, horizontal scroll offset). No GPUI types, fully unit
//!   tested, and also used as the row-editor model in `app::state`.
//! - [`TextFieldView`]: the GPUI entity + element wiring keyboard
//!   actions, clipboard copy/paste/cut, mouse selection, focus and the
//!   platform IME protocol (`EntityInputHandler`, UTF-16 ranges with
//!   marked/composing text). IME behavior itself depends on the platform
//!   backend (Wayland text-input / X11 XIM) and needs a display to prove.
//!
//! Movement and deletion operate on grapheme clusters
//! (`unicode-segmentation`), so combining marks, flag pairs and ZWJ
//! emoji sequences step as single units. The horizontal scroll offset is
//! a grapheme index; the element shapes the full line, counts how many
//! graphemes fit the field width, asks the state to keep the caret
//! visible, and paints the line shifted under an `overflow_hidden`
//! container.

use crate::theme;
use crate::widgets::text_core;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, Entity, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, GlobalElementId, InspectorElementId, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ShapedLine,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill,
    point, prelude::*, px, relative, rgba, size,
};

actions!(
    text_field,
    [
        Backspace,
        Delete,
        DeleteWordBack,
        DeleteWordForward,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        Enter,
        Up,
        Down,
        Paste,
        Cut,
        Copy
    ]
);

/// Events a row-mode text field emits instead of applying the edit
/// itself, so the owning diff view can split/merge rows and move focus
/// (master `RowAction` semantics). Standalone fields ignore row mode
/// and apply edits locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextFieldEvent {
    /// Enter pressed: split the row at the caret.
    EnterPressed,
    /// Backspace at the very start: merge into the previous row.
    BackspaceAtStart,
    /// Delete at the very end: merge the next row into this one.
    DeleteAtEnd,
    /// Up pressed: focus the previous row.
    MoveUp,
    /// Down pressed: focus the next row.
    MoveDown,
    /// Multi-line paste: the owner splits it into rows.
    Paste(String),
    /// Enter pressed in a standalone field (master title `on_submit`).
    Submitted,
}

impl EventEmitter<TextFieldEvent> for TextFieldView {}

/// Visual preset for a text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFieldStyle {
    /// Standalone bordered input (commit title, stash message, ...).
    Standalone,
    /// Borderless inline row editor for diff rows (master
    /// `inline_editor`): transparent, no frame, compact height.
    InlineRow,
}

/// Register the text-field keybindings on the app. Call once at startup.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextField")),
        KeyBinding::new("delete", Delete, Some("TextField")),
        KeyBinding::new("ctrl-backspace", DeleteWordBack, Some("TextField")),
        KeyBinding::new("ctrl-delete", DeleteWordForward, Some("TextField")),
        KeyBinding::new("left", Left, Some("TextField")),
        KeyBinding::new("right", Right, Some("TextField")),
        KeyBinding::new("ctrl-left", WordLeft, Some("TextField")),
        KeyBinding::new("ctrl-right", WordRight, Some("TextField")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextField")),
        KeyBinding::new("shift-right", SelectRight, Some("TextField")),
        KeyBinding::new("shift-ctrl-left", SelectWordLeft, Some("TextField")),
        KeyBinding::new("shift-ctrl-right", SelectWordRight, Some("TextField")),
        KeyBinding::new("enter", Enter, Some("TextField")),
        KeyBinding::new("up", Up, Some("TextField")),
        KeyBinding::new("down", Down, Some("TextField")),
        KeyBinding::new("home", Home, Some("TextField")),
        KeyBinding::new("end", End, Some("TextField")),
        KeyBinding::new("shift-home", SelectHome, Some("TextField")),
        KeyBinding::new("shift-end", SelectEnd, Some("TextField")),
        // GPUI's static Keystroke::parse rejects the secondary modifier
        // alias (it needs parse_with_os); use platform literals instead:
        // Ctrl elsewhere, Cmd on macOS.
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-a", SelectAll, Some("TextField")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-a", SelectAll, Some("TextField")),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-c", Copy, Some("TextField")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", Copy, Some("TextField")),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-v", Paste, Some("TextField")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-v", Paste, Some("TextField")),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-x", Cut, Some("TextField")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-x", Cut, Some("TextField")),
    ]);
}

// ---------------------------------------------------------------------------
// Pure single-line text logic
// ---------------------------------------------------------------------------

/// Hard cap on editor content (bytes). Paste/IME inserts beyond the cap
/// are truncated so a huge clipboard payload cannot freeze the UI thread
/// with whole-text grapheme scans and line shaping.
pub const MAX_EDITOR_BYTES: usize = 512 * 1024;

/// Collapse every run of line breaks (`\n`, `\r\n`, `\r`) into a single
/// space and drop other C0 control characters except tab. This is the
/// single-line paste/insert sanitization: a title must never gain a
/// newline from a multi-line paste.
fn sanitize_single_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut pending_space = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                pending_space = true;
            }
            '\n' => pending_space = true,
            '\t' => {
                if pending_space && !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\t') {
                    out.push(' ');
                }
                pending_space = false;
                out.push(ch);
            }
            ch if ch.is_control() => {}
            ch => {
                if pending_space && !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\t') {
                    out.push(' ');
                }
                pending_space = false;
                out.push(ch);
            }
        }
    }
    out
}

/// Pure-logic state of a single-line text field.
///
/// `cursor` and the selection anchor are UTF-8 byte offsets that always
/// sit on grapheme-cluster boundaries. The selection is the range
/// between anchor and cursor; an empty range means "no selection, caret
/// at `cursor`". `scroll_grapheme` is the index of the first visible
/// grapheme cluster, kept in bounds by [`TextState::ensure_caret_visible`].
#[derive(Debug, Clone, Default)]
pub struct TextState {
    text: String,
    cursor: usize,
    anchor: usize,
    scroll_grapheme: usize,
}

impl TextState {
    pub fn new(text: impl Into<String>) -> Self {
        let text = sanitize_single_line(&text.into());
        let end = text.len();
        Self {
            text,
            cursor: end,
            anchor: end,
            scroll_grapheme: 0,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Normalized selection range (`start <= end`); empty when collapsed.
    pub fn selection_range(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    /// Index of the first visible grapheme cluster.
    pub fn scroll_grapheme(&self) -> usize {
        self.scroll_grapheme
    }

    /// Set the scroll offset directly (clamped to the grapheme count).
    /// Used by the element after measuring how much fits the field.
    pub fn set_scroll_grapheme(&mut self, scroll: usize) {
        self.scroll_grapheme = scroll.min(self.grapheme_count());
    }

    /// Number of grapheme clusters in the text.
    pub fn grapheme_count(&self) -> usize {
        self.text.graphemes(true).count()
    }

    /// Grapheme index of the caret (`0..=grapheme_count`); a caret at the
    /// very end reports `grapheme_count`.
    pub fn caret_grapheme_index(&self) -> usize {
        self.text
            .grapheme_indices(true)
            .filter(|(idx, _)| *idx < self.cursor)
            .count()
    }

    /// Byte offset of grapheme `col` (clamped to the text end).
    pub fn offset_at_grapheme(&self, col: usize) -> usize {
        match self.text.grapheme_indices(true).nth(col) {
            Some((idx, _)) => idx,
            None => self.text.len(),
        }
    }

    /// Byte offset of the first visible grapheme.
    pub fn scroll_byte_offset(&self) -> usize {
        self.byte_at_grapheme(self.scroll_grapheme)
    }

    /// Byte offset where grapheme `index` starts (`text.len()` past the end).
    fn byte_at_grapheme(&self, index: usize) -> usize {
        match self.text.grapheme_indices(true).nth(index) {
            Some((byte, _)) => byte,
            None => self.text.len(),
        }
    }

    /// Byte range covered by `visible` graphemes starting at the scroll
    /// offset. The caret at the end of the text counts as visible when
    /// it sits exactly at the end of this range.
    // Part of the tested pure-logic surface; the element currently
    // derives its window from shaped widths instead.
    #[allow(dead_code)]
    pub fn visible_byte_range(&self, visible: usize) -> Range<usize> {
        let start = self.scroll_grapheme.min(self.grapheme_count());
        let end = start.saturating_add(visible).min(self.grapheme_count());
        self.byte_at_grapheme(start)..self.byte_at_grapheme(end)
    }

    /// Adjust the scroll offset so the caret lies inside a window of
    /// `visible` graphemes starting at the offset. A caret at the very
    /// end is visible in the last window (`scroll + visible == total`).
    pub fn ensure_caret_visible(&mut self, visible: usize) {
        if visible == 0 {
            return;
        }
        let total = self.grapheme_count();
        self.scroll_grapheme = self.scroll_grapheme.min(total);
        let caret = self.caret_grapheme_index();
        if caret < self.scroll_grapheme {
            self.scroll_grapheme = caret;
        } else if caret > self.scroll_grapheme + visible {
            self.scroll_grapheme = caret - visible;
        }
        // Pull the window back inside the text when it overshoots the
        // end (the caret stays visible: it is at most `total`, and
        // `max_scroll + visible == total` whenever the text is longer
        // than the window, or the whole text fits otherwise).
        let max_scroll = total.saturating_sub(visible);
        if self.scroll_grapheme > max_scroll {
            self.scroll_grapheme = max_scroll;
        }
    }

    /// Clamp an offset into bounds and snap it to a char boundary.
    fn clamp_boundary(&self, offset: usize) -> usize {
        text_core::clamp_boundary(&self.text, offset)
    }

    /// Previous grapheme boundary strictly below `offset` (0 at start).
    fn previous_boundary(&self, offset: usize) -> usize {
        text_core::previous_boundary(&self.text, offset)
    }

    /// Next grapheme boundary strictly above `offset` (`len` at end).
    fn next_boundary(&self, offset: usize) -> usize {
        text_core::next_boundary(&self.text, offset)
    }

    /// Start of the previous word: skip separators backwards, then skip
    /// word graphemes backwards.
    fn previous_word_boundary(&self, offset: usize) -> usize {
        text_core::previous_word_boundary(&self.text, offset)
    }

    /// End of the next word: skip separators, then word graphemes.
    fn next_word_boundary(&self, offset: usize) -> usize {
        text_core::next_word_boundary(&self.text, offset)
    }

    /// Move the caret to `offset`, collapsing any selection.
    pub fn move_to(&mut self, offset: usize) {
        let offset = self.clamp_boundary(offset);
        self.cursor = offset;
        self.anchor = offset;
    }

    /// Move the caret end of the selection to `offset`, keeping the anchor.
    pub fn select_to(&mut self, offset: usize) {
        self.cursor = self.clamp_boundary(offset);
    }

    pub fn move_left(&mut self) {
        if self.has_selection() {
            let start = self.selection_range().start;
            self.move_to(start);
        } else {
            let prev = self.previous_boundary(self.cursor);
            self.move_to(prev);
        }
    }

    pub fn move_right(&mut self) {
        if self.has_selection() {
            let end = self.selection_range().end;
            self.move_to(end);
        } else {
            let next = self.next_boundary(self.cursor);
            self.move_to(next);
        }
    }

    pub fn move_word_left(&mut self) {
        let target = self.previous_word_boundary(self.cursor);
        self.move_to(target);
    }

    pub fn move_word_right(&mut self) {
        let target = self.next_word_boundary(self.cursor);
        self.move_to(target);
    }

    pub fn select_left(&mut self) {
        let prev = self.previous_boundary(self.cursor);
        self.select_to(prev);
    }

    pub fn select_right(&mut self) {
        let next = self.next_boundary(self.cursor);
        self.select_to(next);
    }

    pub fn select_word_left(&mut self) {
        let target = self.previous_word_boundary(self.cursor);
        self.select_to(target);
    }

    pub fn select_word_right(&mut self) {
        let target = self.next_word_boundary(self.cursor);
        self.select_to(target);
    }

    pub fn home(&mut self) {
        self.move_to(0);
    }

    pub fn end(&mut self) {
        let len = self.text.len();
        self.move_to(len);
    }

    pub fn select_home(&mut self) {
        self.select_to(0);
    }

    pub fn select_end(&mut self) {
        let len = self.text.len();
        self.select_to(len);
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    /// Replace whatever `range` covers with `replacement` (sanitized to a
    /// single line) and place the caret right after the inserted text.
    pub fn replace_range(&mut self, range: Range<usize>, replacement: &str) {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end.max(start));
        let replacement = sanitize_single_line(replacement);
        let mut next = String::with_capacity(self.text.len() - (end - start) + replacement.len());
        next.push_str(&self.text[..start]);
        next.push_str(&replacement);
        next.push_str(&self.text[end..]);
        self.text = next;
        if self.text.len() > MAX_EDITOR_BYTES {
            let mut cut = MAX_EDITOR_BYTES;
            while cut > 0 && !self.text.is_char_boundary(cut) {
                cut -= 1;
            }
            self.text.truncate(cut);
        }
        self.cursor = (start + replacement.len()).min(self.text.len());
        while self.cursor > 0 && !self.text.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
        self.anchor = self.cursor;
        // Keep the scroll offset inside the (possibly shorter) text; the
        // element refines it against the real field width each frame.
        let total = self.grapheme_count();
        if self.scroll_grapheme > total {
            self.scroll_grapheme = total;
        }
    }

    /// Insert text at the caret, replacing the current selection.
    pub fn insert_str(&mut self, insertion: &str) {
        let range = self.selection_range();
        self.replace_range(range, insertion);
    }

    pub fn backspace(&mut self) {
        if self.has_selection() {
            let range = self.selection_range();
            self.replace_range(range, "");
        } else if self.cursor > 0 {
            let prev = self.previous_boundary(self.cursor);
            self.replace_range(prev..self.cursor, "");
        }
    }

    pub fn delete_forward(&mut self) {
        if self.has_selection() {
            let range = self.selection_range();
            self.replace_range(range, "");
        } else if self.cursor < self.text.len() {
            let next = self.next_boundary(self.cursor);
            self.replace_range(self.cursor..next, "");
        }
    }

    pub fn delete_word_back(&mut self) {
        if self.has_selection() {
            self.backspace();
        } else {
            let target = self.previous_word_boundary(self.cursor);
            self.replace_range(target..self.cursor, "");
        }
    }

    pub fn delete_word_forward(&mut self) {
        if self.has_selection() {
            self.backspace();
        } else {
            let target = self.next_word_boundary(self.cursor);
            let cursor = self.cursor;
            self.replace_range(cursor..target, "");
        }
    }

    /// Text that copy should put on the clipboard, if anything selected.
    pub fn copy_text(&self) -> Option<String> {
        if self.has_selection() {
            Some(self.text[self.selection_range()].to_string())
        } else {
            None
        }
    }

    /// Text that cut should put on the clipboard; also deletes it.
    pub fn cut_text(&mut self) -> Option<String> {
        let copied = self.copy_text()?;
        let range = self.selection_range();
        self.replace_range(range, "");
        Some(copied)
    }

    /// Paste clipboard text; line breaks collapse to single spaces.
    pub fn paste(&mut self, clipboard_text: &str) {
        self.insert_str(clipboard_text);
    }

    /// Masked display form of `text`: one `*` per grapheme cluster,
    /// so the field shows length without revealing any character.
    /// Pure helper shared by the element and its tests.
    pub fn masked_display_text(text: &str) -> String {
        "*".repeat(text.graphemes(true).count())
    }
}

// ---------------------------------------------------------------------------
// GPUI entity + element
// ---------------------------------------------------------------------------

/// Single-line text field entity: owns a [`TextState`], a focus handle
/// and the IME marked-text range, and renders through [`TextElement`].
pub struct TextFieldView {
    focus_handle: FocusHandle,
    state: TextState,
    placeholder: SharedString,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    /// Row-editor mode: Enter/edge keys/paste are emitted as
    /// [`TextFieldEvent`]s for the owner to split/merge rows.
    row_mode: bool,
    style: TextFieldStyle,
    /// Masked (password) mode: display stars instead of the text.
    masked: bool,
}

impl TextFieldView {
    pub fn new(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            state: TextState::new(""),
            placeholder: placeholder.into(),
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            row_mode: false,
            style: TextFieldStyle::Standalone,
            masked: false,
        }
    }

    /// Standalone password/token field: typed text is masked on
    /// screen (one `*` per grapheme), copy/cut are suppressed, and the
    /// real text never appears in the shaped line. The owner reads the
    /// value at submit time and keeps it session-only.
    pub fn new_masked(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            state: TextState::new(""),
            placeholder: placeholder.into(),
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            row_mode: false,
            style: TextFieldStyle::Standalone,
            masked: true,
        }
    }

    /// Borderless row editor for inline diff rows (row mode on).
    pub fn new_inline_row(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            state: TextState::new(""),
            placeholder: "".into(),
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            row_mode: true,
            style: TextFieldStyle::InlineRow,
            masked: false,
        }
    }

    /// Replace the editing state wholesale (owner resync after a
    /// structural transition such as split/merge/revert).
    pub fn replace_state(&mut self, state: TextState, cx: &mut Context<Self>) {
        // Skip no-op replacements: owners resync from observe callbacks,
        // and an unconditional notify here could re-enter that observer
        // forever (busy rollback loop). Compare the full editing state.
        if self.state.text == state.text
            && self.state.cursor == state.cursor
            && self.state.anchor == state.anchor
            && self.state.scroll_grapheme == state.scroll_grapheme
            && self.marked_range.is_none()
        {
            return;
        }
        self.state = state;
        self.marked_range = None;
        cx.notify();
    }

    /// Current editing state (for the owning view to read the text).
    pub fn state(&self) -> &TextState {
        &self.state
    }

    /// Replace the whole content (used when the owner clears the field,
    /// for example after a successful commit).
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.marked_range = None;
        let len = self.state.text().len();
        self.state.replace_range(0..len, text);
        cx.notify();
    }

    fn changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn selection_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn on_backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.row_mode && self.state.cursor() == 0 && !self.state.has_selection() {
            cx.emit(TextFieldEvent::BackspaceAtStart);
            return;
        }
        self.marked_range = None;
        self.state.backspace();
        self.changed(window, cx);
    }

    fn on_delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.row_mode
            && self.state.cursor() >= self.state.text().len()
            && !self.state.has_selection()
        {
            cx.emit(TextFieldEvent::DeleteAtEnd);
            return;
        }
        self.marked_range = None;
        self.state.delete_forward();
        self.changed(window, cx);
    }

    fn on_enter(&mut self, _: &Enter, _window: &mut Window, cx: &mut Context<Self>) {
        if self.row_mode {
            cx.emit(TextFieldEvent::EnterPressed);
        } else {
            cx.emit(TextFieldEvent::Submitted);
        }
    }

    fn on_up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        if self.row_mode {
            cx.emit(TextFieldEvent::MoveUp);
        } else {
            self.state.home();
            self.selection_changed(window, cx);
        }
    }

    fn on_down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        if self.row_mode {
            cx.emit(TextFieldEvent::MoveDown);
        } else {
            self.state.end();
            self.selection_changed(window, cx);
        }
    }

    fn on_delete_word_back(
        &mut self,
        _: &DeleteWordBack,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_range = None;
        self.state.delete_word_back();
        self.changed(window, cx);
    }

    fn on_delete_word_forward(
        &mut self,
        _: &DeleteWordForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_range = None;
        self.state.delete_word_forward();
        self.changed(window, cx);
    }

    fn on_left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        self.state.move_left();
        self.selection_changed(window, cx);
    }

    fn on_right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        self.state.move_right();
        self.selection_changed(window, cx);
    }

    fn on_word_left(&mut self, _: &WordLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.state.move_word_left();
        self.selection_changed(window, cx);
    }

    fn on_word_right(&mut self, _: &WordRight, window: &mut Window, cx: &mut Context<Self>) {
        self.state.move_word_right();
        self.selection_changed(window, cx);
    }

    fn on_select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_left();
        self.selection_changed(window, cx);
    }

    fn on_select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_right();
        self.selection_changed(window, cx);
    }

    fn on_select_word_left(
        &mut self,
        _: &SelectWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.select_word_left();
        self.selection_changed(window, cx);
    }

    fn on_select_word_right(
        &mut self,
        _: &SelectWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.select_word_right();
        self.selection_changed(window, cx);
    }

    fn on_home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.state.home();
        self.selection_changed(window, cx);
    }

    fn on_end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.state.end();
        self.selection_changed(window, cx);
    }

    fn on_select_home(&mut self, _: &SelectHome, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_home();
        self.selection_changed(window, cx);
    }

    fn on_select_end(&mut self, _: &SelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_end();
        self.selection_changed(window, cx);
    }

    fn on_select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_all();
        self.selection_changed(window, cx);
    }

    fn on_paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        match cx.read_from_clipboard() {
            Some(item) => match item.text() {
                Some(text) => {
                    if self.row_mode {
                        // The owner splits multi-line pastes into rows.
                        cx.emit(TextFieldEvent::Paste(text));
                    } else {
                        self.state.paste(&text);
                        self.changed(window, cx);
                    }
                }
                None => log::warn!("clipboard item has no text payload; paste ignored"),
            },
            None => log::warn!("clipboard is empty; paste ignored"),
        }
    }

    fn on_copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.masked {
            // Never place a password on the shared clipboard.
            log::debug!("copy suppressed in masked field");
            return;
        }
        match self.state.copy_text() {
            Some(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            None => log::debug!("copy requested with no selection; nothing written"),
        }
    }

    fn on_cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.masked {
            log::debug!("cut suppressed in masked field");
            return;
        }
        match self.state.cut_text() {
            Some(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.changed(window, cx);
            }
            None => log::debug!("cut requested with no selection; nothing written"),
        }
    }

    /// X offset of the first visible grapheme within the shaped line.
    fn scroll_x(&self, line: &ShapedLine) -> Pixels {
        if self.state.text().is_empty() {
            px(0.)
        } else {
            line.x_for_index(self.state.scroll_byte_offset())
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return self.state.cursor();
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.state.text().len();
        }
        let scroll_x = self.scroll_x(line);
        line.closest_index_for_x(position.x - bounds.left() + scroll_x)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        let index = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.state.select_to(index);
        } else {
            self.state.move_to(index);
        }
        self.selection_changed(window, cx);
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let index = self.index_for_mouse_position(event.position);
            self.state.select_to(index);
            self.selection_changed(window, cx);
        }
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0usize;
        let mut utf8 = 0usize;
        for ch in self.state.text().chars() {
            if utf8 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf16
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8 = 0usize;
        let mut utf16 = 0usize;
        for ch in self.state.text().chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }
}

impl Focusable for TextFieldView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// IME protocol bridge. Raw GPUI exposes the platform IME through
/// `EntityInputHandler` (UTF-16 ranges); composing/marked text arrives
/// via `replace_and_mark_text_in_range`. How far this reaches on Linux
/// depends on the platform backend (Wayland text-input / X11 XIM).
impl EntityInputHandler for TextFieldView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        let start = range.start.min(self.state.text().len());
        let end = range.end.min(self.state.text().len()).max(start);
        *actual_range = Some(self.range_to_utf16(&(start..end)));
        Some(self.state.text()[start..end].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let reversed =
            self.state.cursor() == self.state.selection_range().start && self.state.has_selection();
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.state.selection_range()),
            reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.range_from_utf16(&range_utf16);
        self.state.move_to(range.start);
        self.state.select_to(range.end);
        self.selection_changed(window, cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.state.text().encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        self.changed(window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = match &range_utf16 {
            Some(range_utf16) => self.range_from_utf16(range_utf16),
            None => match &self.marked_range {
                Some(marked) => marked.clone(),
                None => self.state.selection_range(),
            },
        };
        self.state.replace_range(range, new_text);
        self.marked_range = None;
        self.changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = match &range_utf16 {
            Some(range_utf16) => self.range_from_utf16(range_utf16),
            None => match &self.marked_range {
                Some(marked) => marked.clone(),
                None => self.state.selection_range(),
            },
        };
        let sanitized = sanitize_single_line(new_text);
        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_len_utf16 = sanitized.encode_utf16().count();
        self.state.replace_range(range.clone(), &sanitized);
        if sanitized.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(range.start..range.start + sanitized.len());
        }
        match new_selected_range_utf16 {
            Some(selected_utf16) => {
                let start = insertion_start_utf16 + selected_utf16.start.min(inserted_len_utf16);
                let end = insertion_start_utf16 + selected_utf16.end.min(inserted_len_utf16);
                let selected = self.range_from_utf16(&(start..end));
                self.state.move_to(selected.start);
                self.state.select_to(selected.end);
            }
            None => {
                let cursor = self.state.cursor();
                self.state.move_to(cursor);
            }
        }
        self.changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.state.text() {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        let scroll_x = self.scroll_x(last_layout);
        Some(Bounds::from_corners(
            point(
                bounds.left() - scroll_x + last_layout.x_for_index(range.start),
                bounds.top(),
            ),
            point(
                bounds.left() - scroll_x + last_layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        match self.bounds_for_range(range_utf16, bounds, window, cx) {
            Some(bounds) => vec![bounds],
            None => Vec::new(),
        }
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.state.text() {
            return None;
        }
        let scroll_x = self.scroll_x(last_layout);
        let utf8_index = last_layout.closest_index_for_x(line_point.x + scroll_x);
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<TextFieldView>,
}

struct TextPrepaint {
    line: Option<ShapedLine>,
    /// Scroll grapheme the state must adopt before painting, computed in
    /// prepaint from the shaped widths and the field bounds.
    scroll_update: Option<usize>,
}

impl gpui::Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = TextPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        // Masked fields shape stars, never the secret itself. The
        // placeholder still shows while the real text is empty.
        let content: SharedString = if input.masked && !input.state.text().is_empty() {
            TextState::masked_display_text(input.state.text()).into()
        } else {
            input.state.text().to_string().into()
        };
        let show_marked =
            !input.masked && !content.is_empty() && content.as_ref() == input.state.text();
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), theme::placeholder_color().into())
        } else {
            (content, style.color)
        };

        let base_run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs: Vec<TextRun> = match input.marked_range.as_ref() {
            Some(marked) if show_marked => {
                let marked_start = marked.start.min(display_text.len());
                let marked_end = marked.end.min(display_text.len()).max(marked_start);
                let mut runs = Vec::new();
                if marked_start > 0 {
                    runs.push(TextRun {
                        len: marked_start,
                        ..base_run.clone()
                    });
                }
                if marked_end > marked_start {
                    runs.push(TextRun {
                        len: marked_end - marked_start,
                        underline: Some(UnderlineStyle {
                            color: Some(base_run.color),
                            thickness: px(1.0),
                            wavy: false,
                        }),
                        ..base_run.clone()
                    });
                }
                if display_text.len() > marked_end {
                    runs.push(TextRun {
                        len: display_text.len() - marked_end,
                        ..base_run.clone()
                    });
                }
                if runs.is_empty() {
                    vec![base_run]
                } else {
                    runs
                }
            }
            _ => vec![base_run],
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        // Count graphemes that fit between the scroll offset and the
        // right edge, then ask a probe copy of the state where the
        // caret would scroll. Applied in paint before drawing.
        let scroll_update = if input.state.text().is_empty() {
            None
        } else {
            let scroll_offset = input.state.scroll_byte_offset();
            let scroll_x = line.x_for_index(scroll_offset);
            let width = bounds.size.width;
            let mut visible = 0usize;
            for (byte, _) in input.state.text().grapheme_indices(true) {
                if byte < scroll_offset {
                    continue;
                }
                if line.x_for_index(byte) - scroll_x <= width {
                    visible += 1;
                } else {
                    break;
                }
            }
            // The caret at the very end also needs its slot.
            let mut probe = input.state.clone();
            probe.ensure_caret_visible(visible.max(1));
            let wanted = probe.scroll_grapheme();
            if wanted != input.state.scroll_grapheme() {
                Some(wanted)
            } else {
                None
            }
        };

        TextPrepaint {
            line: Some(line),
            scroll_update,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            gpui::ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        match prepaint.line.take() {
            Some(line) => {
                if let Some(scroll) = prepaint.scroll_update {
                    self.input.update(cx, |input, _cx| {
                        input.state.set_scroll_grapheme(scroll);
                    });
                }
                let (scroll_x, selected_range, cursor) = {
                    let input = self.input.read(cx);
                    (
                        if input.state.text().is_empty() {
                            px(0.)
                        } else {
                            line.x_for_index(input.state.scroll_byte_offset())
                        },
                        input.state.selection_range(),
                        input.state.cursor(),
                    )
                };
                if !selected_range.is_empty() {
                    window.paint_quad(fill(
                        Bounds::from_corners(
                            point(
                                bounds.left() - scroll_x + line.x_for_index(selected_range.start),
                                bounds.top(),
                            ),
                            point(
                                bounds.left() - scroll_x + line.x_for_index(selected_range.end),
                                bounds.bottom(),
                            ),
                        ),
                        theme::selection_color(),
                    ));
                }
                let origin = point(bounds.origin.x - scroll_x, bounds.origin.y);
                if let Err(err) = line.paint(
                    origin,
                    window.line_height(),
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                ) {
                    log::error!("failed to paint text line: {err:#}");
                }
                if focus_handle.is_focused(window) && selected_range.is_empty() {
                    let caret_x =
                        bounds.left() - scroll_x + line.x_for_index(cursor.min(line.text.len()));
                    window.paint_quad(fill(
                        Bounds::new(
                            point(caret_x, bounds.top()),
                            size(px(2.), bounds.bottom() - bounds.top()),
                        ),
                        theme::accent(),
                    ));
                }
                self.input.update(cx, |input, _cx| {
                    input.last_layout = Some(line);
                    input.last_bounds = Some(bounds);
                });
            }
            None => log::error!("text element painted without a shaped line"),
        }
    }
}

impl Render for TextFieldView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .key_context("TextField")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::on_backspace))
            .on_action(cx.listener(Self::on_delete))
            .on_action(cx.listener(Self::on_delete_word_back))
            .on_action(cx.listener(Self::on_delete_word_forward))
            .on_action(cx.listener(Self::on_left))
            .on_action(cx.listener(Self::on_right))
            .on_action(cx.listener(Self::on_word_left))
            .on_action(cx.listener(Self::on_word_right))
            .on_action(cx.listener(Self::on_select_left))
            .on_action(cx.listener(Self::on_select_right))
            .on_action(cx.listener(Self::on_select_word_left))
            .on_action(cx.listener(Self::on_select_word_right))
            .on_action(cx.listener(Self::on_select_all))
            .on_action(cx.listener(Self::on_home))
            .on_action(cx.listener(Self::on_end))
            .on_action(cx.listener(Self::on_select_home))
            .on_action(cx.listener(Self::on_select_end))
            .on_action(cx.listener(Self::on_paste))
            .on_action(cx.listener(Self::on_cut))
            .on_action(cx.listener(Self::on_copy))
            .on_action(cx.listener(Self::on_enter))
            .on_action(cx.listener(Self::on_up))
            .on_action(cx.listener(Self::on_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .when(self.style == TextFieldStyle::Standalone, |this| {
                this.bg(theme::input_background())
                    .border_1()
                    .border_color(theme::border_color())
                    .rounded(px(theme::RADIUS_INPUT))
                    .line_height(px(24.))
                    .text_size(px(theme::TEXT_SIZE_BODY))
                    .focus(|this| this.border_color(theme::accent()))
            })
            .when(self.style == TextFieldStyle::InlineRow, |this| {
                this.bg(rgba(0x00000000))
                    .line_height(px(20.))
                    .text_size(px(theme::TEXT_SIZE_BUTTON))
            })
            .text_color(theme::text_primary())
            .child(
                div()
                    .when(self.style == TextFieldStyle::Standalone, |this| {
                        this.h(px(24. + 4. * 2.)).p(px(4.))
                    })
                    .when(self.style == TextFieldStyle::InlineRow, |this| {
                        this.h(px(20.)).p(px(2.))
                    })
                    .w_full()
                    .overflow_hidden()
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::TextState;

    #[test]
    fn insert_appends_and_advances_caret() {
        let mut state = TextState::new("");
        state.insert_str("hello");
        assert_eq!(state.text(), "hello");
        assert_eq!(state.cursor(), 5);
        state.insert_str("!");
        assert_eq!(state.text(), "hello!");
        assert_eq!(state.cursor(), 6);
    }

    #[test]
    fn backspace_and_delete_forward() {
        let mut state = TextState::new("abc");
        state.backspace();
        assert_eq!(state.text(), "ab");
        state.move_to(0);
        state.delete_forward();
        assert_eq!(state.text(), "b");
        state.backspace();
        assert_eq!(state.text(), "b");
    }

    #[test]
    fn insert_replaces_selection() {
        let mut state = TextState::new("replace me please");
        state.move_to(8);
        state.select_to(10);
        state.insert_str("X");
        assert_eq!(state.text(), "replace X please");
        assert_eq!(state.cursor(), 9);
    }

    #[test]
    fn arrows_collapse_selection_to_edge() {
        let mut state = TextState::new("abcdef");
        state.move_to(2);
        state.select_to(5);
        state.move_left();
        assert_eq!(state.cursor(), 2);
        state.move_to(1);
        state.select_to(4);
        state.move_right();
        assert_eq!(state.cursor(), 4);
    }

    #[test]
    fn word_movement_and_delete_word() {
        let mut state = TextState::new("hello wide world");
        state.move_word_left();
        assert_eq!(state.cursor(), 11);
        state.move_word_left();
        assert_eq!(state.cursor(), 6);
        state.move_word_right();
        assert_eq!(state.cursor(), 10);
        let mut state = TextState::new("hello wide world");
        state.delete_word_back();
        assert_eq!(state.text(), "hello wide ");
        state.home();
        state.delete_word_forward();
        assert_eq!(state.text(), " wide ");
    }

    #[test]
    fn paste_collapses_newlines_to_spaces() {
        let mut state = TextState::new("");
        state.paste("line one\nline two\r\nline three\rline four");
        assert_eq!(state.text(), "line one line two line three line four");
    }

    #[test]
    fn cut_and_copy_text() {
        let mut state = TextState::new("abcdef");
        state.move_to(2);
        state.select_to(4);
        assert_eq!(state.copy_text(), Some("cd".to_string()));
        assert_eq!(state.cut_text(), Some("cd".to_string()));
        assert_eq!(state.text(), "abef");
        assert_eq!(state.cut_text(), None);
    }

    #[test]
    fn combining_sequence_is_one_grapheme() {
        // "e" + combining acute + "x": three chars, two graphemes.
        let mut state = TextState::new("e\u{0301}x");
        assert_eq!(state.grapheme_count(), 2);
        state.backspace();
        assert_eq!(state.text(), "e\u{0301}");
        state.backspace();
        assert_eq!(state.text(), "");
    }

    #[test]
    fn flag_pair_is_one_grapheme() {
        let mut state = TextState::new("a🇫🇷b");
        assert_eq!(state.grapheme_count(), 3);
        state.move_left();
        state.move_left();
        // Caret sits before the flag, i.e. right after "a".
        assert_eq!(state.cursor(), 1);
        state.delete_forward();
        assert_eq!(state.text(), "ab");
    }

    #[test]
    fn zwj_emoji_is_one_grapheme() {
        let family = "👨\u{200d}👩\u{200d}👧";
        let mut state = TextState::new(family);
        assert_eq!(state.grapheme_count(), 1);
        state.backspace();
        assert_eq!(state.text(), "");
    }

    #[test]
    fn multibyte_movement_steps_by_grapheme() {
        let mut state = TextState::new("aé🙂b");
        assert_eq!(state.grapheme_count(), 4);
        state.move_left();
        // Caret sits before "b", right after the emoji grapheme.
        assert_eq!(state.cursor(), 7);
        state.backspace();
        assert_eq!(state.text(), "aéb");
        assert_eq!(state.cursor(), 3);
    }

    #[test]
    fn scroll_follows_caret_to_end() {
        let mut state = TextState::new("abcdefghij");
        state.ensure_caret_visible(3);
        assert_eq!(state.scroll_grapheme(), 7);
        assert_eq!(state.visible_byte_range(3), 7..10);
        assert_eq!(state.scroll_byte_offset(), 7);
    }

    #[test]
    fn scroll_returns_home_with_caret() {
        let mut state = TextState::new("abcdefghij");
        state.ensure_caret_visible(3);
        assert_eq!(state.scroll_grapheme(), 7);
        state.home();
        state.ensure_caret_visible(3);
        assert_eq!(state.scroll_grapheme(), 0);
        assert_eq!(state.visible_byte_range(3), 0..3);
    }

    #[test]
    fn scroll_window_slides_by_one_when_caret_passes_edge() {
        let mut state = TextState::new("abcdefghij");
        state.move_to(0);
        state.ensure_caret_visible(4);
        assert_eq!(state.scroll_grapheme(), 0);
        state.move_to(4);
        state.ensure_caret_visible(4);
        // Caret at grapheme 4 is the right-edge slot of window 0..4.
        assert_eq!(state.scroll_grapheme(), 0);
        state.move_to(5);
        state.ensure_caret_visible(4);
        assert_eq!(state.scroll_grapheme(), 1);
        assert_eq!(state.visible_byte_range(4), 1..5);
    }

    #[test]
    fn scroll_clamps_after_text_shrinks() {
        let mut state = TextState::new("abcdefghij");
        state.ensure_caret_visible(3);
        assert_eq!(state.scroll_grapheme(), 7);
        state.select_all();
        state.insert_str("ab");
        state.ensure_caret_visible(3);
        assert_eq!(state.scroll_grapheme(), 0);
        assert_eq!(state.visible_byte_range(3), 0..2);
    }

    #[test]
    fn scroll_counts_graphemes_not_bytes() {
        let mut state = TextState::new("éééééé");
        // Caret at end (grapheme 6), window of 2.
        state.ensure_caret_visible(2);
        assert_eq!(state.scroll_grapheme(), 4);
        assert_eq!(state.visible_byte_range(2), 8..12);
    }

    /// Regression test for the startup panic: `KeyBinding::new` parses
    /// eagerly with the static `Keystroke::parse`, which rejects the
    /// secondary modifier alias (and any other invalid literal) before
    /// any window opens. This enumerates every keystroke string
    /// registered by `text_field::init`, `text_area::init`, and the app
    /// `run()` bind site — keep it in sync with those lists.
    #[test]
    fn every_registered_keystroke_parses() {
        let mut keystrokes: Vec<&'static str> = vec![
            // text_field::init and text_area::init (shared literals)
            "backspace",
            "delete",
            "ctrl-backspace",
            "ctrl-delete",
            "left",
            "right",
            "up",
            "down",
            "ctrl-left",
            "ctrl-right",
            "shift-left",
            "shift-right",
            "shift-ctrl-left",
            "shift-ctrl-right",
            "shift-up",
            "shift-down",
            "home",
            "end",
            "shift-home",
            "shift-end",
            // text_field::init only
            "enter",
            // app::run only
            "escape",
        ];
        #[cfg(not(target_os = "macos"))]
        keystrokes.extend(["ctrl-a", "ctrl-c", "ctrl-v", "ctrl-x", "ctrl-q"]);
        #[cfg(target_os = "macos")]
        keystrokes.extend(["cmd-a", "cmd-c", "cmd-v", "cmd-x", "cmd-q"]);
        for keystroke in keystrokes {
            assert!(
                gpui::Keystroke::parse(keystroke).is_ok(),
                "invalid keystroke literal registered by the app: {keystroke}"
            );
        }
    }

    #[test]
    fn move_to_clamps_into_bounds() {
        let mut state = TextState::new("abc");
        state.move_to(usize::MAX);
        assert_eq!(state.cursor(), 3);
    }

    #[test]
    fn masked_display_hides_every_grapheme() {
        assert_eq!(TextState::masked_display_text(""), "");
        assert_eq!(TextState::masked_display_text("secret"), "******");
        // One star per grapheme, not per char or byte.
        assert_eq!(TextState::masked_display_text("e\u{0301}🙂x"), "***");
        assert!(!TextState::masked_display_text("hunter2").contains("hunter2"));
    }
}
