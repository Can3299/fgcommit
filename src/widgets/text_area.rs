//! Multi-line text area built directly on raw GPUI.
//!
//! The commit-body editor. Mirrors `text_field`'s raw approach:
//! - [`MultiLineState`]: pure editing logic over a `\n`-normalized
//!   string — grapheme-aware caret/selection, per-line Home/End,
//!   vertical movement with a remembered grapheme column, word
//!   movement, and multi-line paste preserved verbatim (line endings
//!   normalized to `\n`). Fully unit tested, no GPUI types.
//! - [`TextAreaView`]: GPUI entity + per-line shaped element wiring
//!   keyboard actions, clipboard, mouse selection, focus and the
//!   platform IME protocol (`EntityInputHandler`). Vertical scrolling
//!   is provided by the surrounding `overflow_scroll` container; the
//!   element requests its full content height.
//!
//! Bound to `AppState::commit_body` (a plain `String`): the owning view
//! mirrors the entity text into the model on every render, exactly like
//! the single-line title field.

use crate::theme;
use crate::widgets::text_core;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, Entity, EntityInputHandler,
    FocusHandle, Focusable, GlobalElementId, InspectorElementId, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, ShapedLine,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill,
    point, prelude::*, px, relative, size,
};

actions!(
    text_area,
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
        Up,
        Down,
        SelectUp,
        SelectDown,
        Paste,
        Cut,
        Copy
    ]
);

/// Register the text-area keybindings on the app. Call once at startup.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextArea")),
        KeyBinding::new("delete", Delete, Some("TextArea")),
        KeyBinding::new("ctrl-backspace", DeleteWordBack, Some("TextArea")),
        KeyBinding::new("ctrl-delete", DeleteWordForward, Some("TextArea")),
        KeyBinding::new("left", Left, Some("TextArea")),
        KeyBinding::new("right", Right, Some("TextArea")),
        KeyBinding::new("up", Up, Some("TextArea")),
        KeyBinding::new("down", Down, Some("TextArea")),
        KeyBinding::new("ctrl-left", WordLeft, Some("TextArea")),
        KeyBinding::new("ctrl-right", WordRight, Some("TextArea")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextArea")),
        KeyBinding::new("shift-right", SelectRight, Some("TextArea")),
        KeyBinding::new("shift-up", SelectUp, Some("TextArea")),
        KeyBinding::new("shift-down", SelectDown, Some("TextArea")),
        KeyBinding::new("shift-ctrl-left", SelectWordLeft, Some("TextArea")),
        KeyBinding::new("shift-ctrl-right", SelectWordRight, Some("TextArea")),
        KeyBinding::new("home", Home, Some("TextArea")),
        KeyBinding::new("end", End, Some("TextArea")),
        KeyBinding::new("shift-home", SelectHome, Some("TextArea")),
        KeyBinding::new("shift-end", SelectEnd, Some("TextArea")),
        // GPUI's static Keystroke::parse rejects the secondary modifier
        // alias (it needs parse_with_os); use platform literals instead:
        // Ctrl elsewhere, Cmd on macOS.
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-a", SelectAll, Some("TextArea")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-a", SelectAll, Some("TextArea")),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-c", Copy, Some("TextArea")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", Copy, Some("TextArea")),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-v", Paste, Some("TextArea")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-v", Paste, Some("TextArea")),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-x", Cut, Some("TextArea")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-x", Cut, Some("TextArea")),
    ]);
}

// ---------------------------------------------------------------------------
// Pure multi-line text logic
// ---------------------------------------------------------------------------

/// Normalize line endings to `\n` (keeping multi-line paste intact) and
/// drop C0 control characters except tab and newline.
pub(crate) fn sanitize_multi_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(ch),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

/// Pure-logic state of a multi-line text area. Offsets are UTF-8 byte
/// positions on grapheme boundaries; lines are split on `\n`.
#[derive(Debug, Clone, Default)]
pub struct MultiLineState {
    text: String,
    cursor: usize,
    anchor: usize,
    /// Remembered grapheme column for consecutive Up/Down movement.
    preferred_column: Option<usize>,
}

impl MultiLineState {
    pub fn new(text: impl Into<String>) -> Self {
        let text = sanitize_multi_line(&text.into());
        let end = text.len();
        Self {
            text,
            cursor: end,
            anchor: end,
            preferred_column: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection_range(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    /// Lines split on `\n` (a trailing newline yields a final empty line).
    pub fn lines(&self) -> Vec<&str> {
        self.text.split('\n').collect()
    }

    /// Byte offset of each line start (first entry always 0).
    pub fn line_starts(&self) -> Vec<usize> {
        let mut starts = vec![0usize];
        for (idx, ch) in self.text.char_indices() {
            if ch == '\n' {
                starts.push(idx + 1);
            }
        }
        starts
    }

    /// `(line index, grapheme column)` for a byte offset.
    pub fn line_col_of(&self, offset: usize) -> (usize, usize) {
        let offset = offset.min(self.text.len());
        let starts = self.line_starts();
        let mut line = 0usize;
        for (idx, start) in starts.iter().enumerate() {
            if *start <= offset {
                line = idx;
            } else {
                break;
            }
        }
        let start = starts[line];
        let col = self.text[start..offset].graphemes(true).count();
        (line, col)
    }

    /// Byte offset of `(line, grapheme column)`, clamped to the line end.
    pub fn offset_at(&self, line: usize, col: usize) -> usize {
        let starts = self.line_starts();
        let line = line.min(starts.len().saturating_sub(1));
        let start = starts[line];
        let end = self.line_end(line);
        let slice = &self.text[start..end];
        match slice.grapheme_indices(true).nth(col) {
            Some((rel, _)) => start + rel,
            None => end,
        }
    }

    /// Byte offset just before the newline ending `line` (or text end).
    pub fn line_end(&self, line: usize) -> usize {
        let starts = self.line_starts();
        let line = line.min(starts.len().saturating_sub(1));
        let start = starts[line];
        match self.text[start..].find('\n') {
            Some(rel) => start + rel,
            None => self.text.len(),
        }
    }

    fn clamp_boundary(&self, offset: usize) -> usize {
        text_core::clamp_boundary(&self.text, offset)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        text_core::previous_boundary(&self.text, offset)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        text_core::next_boundary(&self.text, offset)
    }

    fn previous_word_boundary(&self, offset: usize) -> usize {
        text_core::previous_word_boundary(&self.text, offset)
    }

    fn next_word_boundary(&self, offset: usize) -> usize {
        text_core::next_word_boundary(&self.text, offset)
    }

    /// Move caret+anchor to `offset`, clearing the vertical column memory.
    pub fn move_to(&mut self, offset: usize) {
        let offset = self.clamp_boundary(offset);
        self.cursor = offset;
        self.anchor = offset;
        self.preferred_column = None;
    }

    /// Move only the caret end of the selection.
    pub fn select_to(&mut self, offset: usize) {
        self.cursor = self.clamp_boundary(offset);
        self.preferred_column = None;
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

    /// Vertical move by `delta` lines keeping the remembered column.
    fn vertical_target(&mut self, delta: i32) -> usize {
        let (line, col) = self.line_col_of(self.cursor);
        let column = self.preferred_column.unwrap_or(col);
        let total = self.line_starts().len();
        let target_line = (line as i32 + delta).clamp(0, total.saturating_sub(1) as i32) as usize;
        self.preferred_column = Some(column);
        self.offset_at(target_line, column)
    }

    pub fn move_up(&mut self) {
        let target = self.vertical_target(-1);
        self.cursor = target;
        self.anchor = target;
    }

    pub fn move_down(&mut self) {
        let target = self.vertical_target(1);
        self.cursor = target;
        self.anchor = target;
    }

    pub fn select_up(&mut self) {
        let target = self.vertical_target(-1);
        self.cursor = target;
    }

    pub fn select_down(&mut self) {
        let target = self.vertical_target(1);
        self.cursor = target;
    }

    pub fn home(&mut self) {
        let (line, _) = self.line_col_of(self.cursor);
        let start = self.offset_at(line, 0);
        self.move_to(start);
    }

    pub fn end(&mut self) {
        let (line, _) = self.line_col_of(self.cursor);
        let end = self.line_end(line);
        self.move_to(end);
    }

    pub fn select_home(&mut self) {
        let (line, _) = self.line_col_of(self.cursor);
        let start = self.offset_at(line, 0);
        self.select_to(start);
    }

    pub fn select_end(&mut self) {
        let (line, _) = self.line_col_of(self.cursor);
        let end = self.line_end(line);
        self.select_to(end);
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
        self.preferred_column = None;
    }

    pub fn replace_range(&mut self, range: Range<usize>, replacement: &str) {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end.max(start));
        let replacement = sanitize_multi_line(replacement);
        let mut next = String::with_capacity(self.text.len() - (end - start) + replacement.len());
        next.push_str(&self.text[..start]);
        next.push_str(&replacement);
        next.push_str(&self.text[end..]);
        self.text = next;
        if self.text.len() > crate::widgets::text_field::MAX_EDITOR_BYTES {
            let mut cut = crate::widgets::text_field::MAX_EDITOR_BYTES;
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
        self.preferred_column = None;
    }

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

    pub fn copy_text(&self) -> Option<String> {
        if self.has_selection() {
            Some(self.text[self.selection_range()].to_string())
        } else {
            None
        }
    }

    pub fn cut_text(&mut self) -> Option<String> {
        let copied = self.copy_text()?;
        let range = self.selection_range();
        self.replace_range(range, "");
        Some(copied)
    }

    /// Paste clipboard text preserving its line breaks (normalized).
    pub fn paste(&mut self, clipboard_text: &str) {
        self.insert_str(clipboard_text);
    }
}

/// Map a Y offset within the painted text element to a line index.
///
/// Negative offsets clamp to the first line and offsets past the end
/// clamp to the last line. The float-to-`usize` conversion saturates,
/// so no input can panic or wrap; a non-positive or non-finite line
/// height, or an empty line list, yields line 0.
fn line_index_for_y(local_y: f32, line_height: f32, line_count: usize) -> usize {
    if line_count == 0 || !line_height.is_finite() || line_height <= 0. {
        return 0;
    }
    ((local_y / line_height).floor().max(0.) as usize).min(line_count.saturating_sub(1))
}

// ---------------------------------------------------------------------------
// GPUI entity + element
// ---------------------------------------------------------------------------

/// Fixed viewport height of the commit-body scroll container (must match
/// the `h(px(..))` in `TextAreaView::render`).
const VIEW_HEIGHT_PX: f32 = 180.;

/// Multi-line text area entity: owns a [`MultiLineState`] and renders
/// through [`TextAreaElement`] with one shaped line per text line.
pub struct TextAreaView {
    focus_handle: FocusHandle,
    state: MultiLineState,
    placeholder: SharedString,
    marked_range: Option<Range<usize>>,
    last_lines: Vec<ShapedLine>,
    last_starts: Vec<usize>,
    last_bounds: Option<Bounds<Pixels>>,
    last_line_height: Pixels,
    is_selecting: bool,
    scroll_handle: ScrollHandle,
    /// Last caret (line, grapheme col) the viewport was scrolled to, so
    /// user scrolling is not fought on every repaint.
    last_caret: Option<(usize, usize)>,
}

impl TextAreaView {
    pub fn new(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            state: MultiLineState::new(""),
            placeholder: placeholder.into(),
            marked_range: None,
            last_lines: Vec::new(),
            last_starts: Vec::new(),
            last_bounds: None,
            last_line_height: px(20.),
            is_selecting: false,
            scroll_handle: ScrollHandle::new(),
            last_caret: None,
        }
    }

    /// Current editing state (for the owning view to read the text).
    pub fn state(&self) -> &MultiLineState {
        &self.state
    }

    /// Replace the whole content (used when the owner clears the field,
    /// for example after a successful commit).
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.marked_range = None;
        self.last_caret = None;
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
        self.marked_range = None;
        self.state.backspace();
        self.changed(window, cx);
    }

    fn on_delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        self.state.delete_forward();
        self.changed(window, cx);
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

    fn on_up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        self.state.move_up();
        self.selection_changed(window, cx);
    }

    fn on_down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        self.state.move_down();
        self.selection_changed(window, cx);
    }

    fn on_select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_up();
        self.selection_changed(window, cx);
    }

    fn on_select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_down();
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
                    self.state.paste(&text);
                    self.changed(window, cx);
                }
                None => log::warn!("clipboard item has no text payload; paste ignored"),
            },
            None => log::warn!("clipboard is empty; paste ignored"),
        }
    }

    fn on_copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        match self.state.copy_text() {
            Some(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            None => log::debug!("copy requested with no selection; nothing written"),
        }
    }

    fn on_cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.cut_text() {
            Some(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.changed(window, cx);
            }
            None => log::debug!("cut requested with no selection; nothing written"),
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.last_bounds.as_ref() else {
            return self.state.cursor();
        };
        if self.last_lines.is_empty() {
            return self.state.cursor();
        }
        let local = bounds.localize(&position);
        let local = match local {
            Some(point) => point,
            None => return self.state.cursor(),
        };
        let lh = f32::from(self.last_line_height);
        let line_idx = line_index_for_y(f32::from(local.y), lh, self.last_lines.len());
        let line_start = self.last_starts.get(line_idx).copied().unwrap_or(0);
        match self.last_lines.get(line_idx) {
            Some(line) => line_start + line.closest_index_for_x(local.x),
            None => self.state.cursor(),
        }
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

impl Focusable for TextAreaView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// IME protocol bridge (UTF-16 ranges, marked text); see `text_field`
/// for the single-line counterpart. Bounds are per-line: the returned
/// rectangle spans the caret's line, which is what IME candidate
/// anchoring needs.
impl EntityInputHandler for TextAreaView {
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
        let sanitized = sanitize_multi_line(new_text);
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
        if self.last_lines.is_empty() {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        let (line_idx, _) = self.state.line_col_of(range.start);
        let line = self.last_lines.get(line_idx)?;
        if line.text != self.state.lines().get(line_idx).copied().unwrap_or("") {
            return None;
        }
        let line_start = self.last_starts.get(line_idx).copied().unwrap_or(0);
        let line_end = self.state.line_end(line_idx);
        let start_rel = range.start.saturating_sub(line_start).min(line.text.len());
        let end_rel = if range.end <= line_end {
            range.end.saturating_sub(line_start).min(line.text.len())
        } else {
            line.text.len()
        };
        let lh = self.last_line_height;
        let top = bounds.top() + lh * line_idx as f32;
        Some(Bounds::from_corners(
            point(bounds.left() + line.x_for_index(start_rel), top),
            point(bounds.left() + line.x_for_index(end_rel), top + lh),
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
        let utf8_index = self.index_for_mouse_position(point);
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextAreaElement {
    input: Entity<TextAreaView>,
}

struct TextAreaPrepaint {
    lines: Vec<ShapedLine>,
}

impl gpui::Element for TextAreaElement {
    type RequestLayoutState = ();
    type PrepaintState = TextAreaPrepaint;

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
        let line_count = self.input.read(cx).state.lines().len().max(1);
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = (window.line_height() * line_count as f32).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let text_system = window.text_system();

        let mut shaped_lines: Vec<ShapedLine> = Vec::new();
        if input.state.text().is_empty() {
            let run = TextRun {
                len: input.placeholder.len(),
                font: style.font(),
                color: theme::placeholder_color().into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            shaped_lines.push(text_system.shape_line(
                input.placeholder.clone(),
                font_size,
                &[run],
                None,
            ));
        } else {
            let starts = input.state.line_starts();
            for (line_idx, line_text) in input.state.lines().iter().enumerate() {
                let line_start = starts.get(line_idx).copied().unwrap_or(0);
                let line_end = line_start + line_text.len();
                let base = TextRun {
                    len: line_text.len(),
                    font: style.font(),
                    color: style.color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let runs: Vec<TextRun> = match input.marked_range.as_ref() {
                    Some(marked) => {
                        let m_start = marked.start.max(line_start).min(line_end);
                        let m_end = marked.end.max(line_start).min(line_end);
                        let (s, e) = (
                            m_start.saturating_sub(line_start),
                            m_end.saturating_sub(line_start),
                        );
                        let mut runs = Vec::new();
                        if e > s {
                            if s > 0 {
                                runs.push(TextRun {
                                    len: s,
                                    ..base.clone()
                                });
                            }
                            runs.push(TextRun {
                                len: e - s,
                                underline: Some(UnderlineStyle {
                                    color: Some(base.color),
                                    thickness: px(1.0),
                                    wavy: false,
                                }),
                                ..base.clone()
                            });
                            if line_text.len() > e {
                                runs.push(TextRun {
                                    len: line_text.len() - e,
                                    ..base.clone()
                                });
                            }
                        }
                        if runs.is_empty() { vec![base] } else { runs }
                    }
                    None => vec![base],
                };
                let shared: SharedString = (*line_text).to_string().into();
                shaped_lines.push(text_system.shape_line(shared, font_size, &runs, None));
            }
        }
        TextAreaPrepaint {
            lines: shaped_lines,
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
        let line_height = window.line_height();
        let lines = std::mem::take(&mut prepaint.lines);
        {
            let input = self.input.read(cx);
            let selected = input.state.selection_range();
            let starts = input.state.line_starts();
            if !selected.is_empty() {
                for (idx, line) in lines.iter().enumerate() {
                    let line_start = starts.get(idx).copied().unwrap_or(0);
                    let line_end = line_start + line.text.len();
                    let sel_start = selected.start.max(line_start).min(line_end);
                    let sel_end = selected.end.max(line_start).min(line_end);
                    if sel_end > sel_start {
                        let top = bounds.top() + line_height * idx as f32;
                        window.paint_quad(fill(
                            Bounds::from_corners(
                                point(
                                    bounds.left() + line.x_for_index(sel_start - line_start),
                                    top,
                                ),
                                point(
                                    bounds.left() + line.x_for_index(sel_end - line_start),
                                    top + line_height,
                                ),
                            ),
                            theme::selection_color(),
                        ));
                    }
                }
            }
        }
        for (idx, line) in lines.iter().enumerate() {
            let origin = point(bounds.left(), bounds.top() + line_height * idx as f32);
            if let Err(err) =
                line.paint(origin, line_height, gpui::TextAlign::Left, None, window, cx)
            {
                log::error!("failed to paint text line: {err:#}");
            }
        }
        if focus_handle.is_focused(window) {
            let input = self.input.read(cx);
            if !input.state.has_selection() {
                let (line_idx, _) = input.state.line_col_of(input.state.cursor());
                if let Some(line) = lines.get(line_idx) {
                    let line_start = input
                        .state
                        .line_starts()
                        .get(line_idx)
                        .copied()
                        .unwrap_or(0);
                    let rel = input
                        .state
                        .cursor()
                        .saturating_sub(line_start)
                        .min(line.text.len());
                    let top = bounds.top() + line_height * line_idx as f32;
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.left() + line.x_for_index(rel), top),
                            size(px(2.), line_height),
                        ),
                        theme::accent(),
                    ));
                }
            }
        }
        let starts = self.input.read(cx).state.line_starts();
        self.input.update(cx, |input, _cx| {
            input.last_lines = lines;
            input.last_starts = starts;
            input.last_bounds = Some(bounds);
            input.last_line_height = line_height;
            // Keep the caret visible when it moves (typing, arrows, paste):
            // scroll only on caret change so manual scrolling is respected.
            let (line_idx, col) = input.state.line_col_of(input.state.cursor());
            if input.focus_handle.is_focused(window) && input.last_caret != Some((line_idx, col)) {
                input.last_caret = Some((line_idx, col));
                let caret_top = 8.0 + f32::from(line_height) * line_idx as f32;
                let caret_bottom = caret_top + f32::from(line_height);
                let offset_y = f32::from(input.scroll_handle.offset().y);
                let view_top = -offset_y;
                let view_bottom = view_top + VIEW_HEIGHT_PX;
                let new_offset_y = if caret_top < view_top {
                    -caret_top
                } else if caret_bottom > view_bottom {
                    -(caret_bottom - VIEW_HEIGHT_PX)
                } else {
                    offset_y
                };
                if new_offset_y != offset_y {
                    input
                        .scroll_handle
                        .set_offset(point(input.scroll_handle.offset().x, px(new_offset_y)));
                }
            }
        });
    }
}

impl Render for TextAreaView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .key_context("TextArea")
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
            .on_action(cx.listener(Self::on_up))
            .on_action(cx.listener(Self::on_down))
            .on_action(cx.listener(Self::on_select_up))
            .on_action(cx.listener(Self::on_select_down))
            .on_action(cx.listener(Self::on_paste))
            .on_action(cx.listener(Self::on_cut))
            .on_action(cx.listener(Self::on_copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .bg(theme::input_background())
            .border_1()
            .border_color(theme::border_color())
            .rounded(px(theme::RADIUS_INPUT))
            .focus(|this| this.border_color(theme::accent()))
            .text_color(theme::text_primary())
            .line_height(px(20.))
            .text_size(px(theme::TEXT_SIZE_BODY))
            .child(
                div()
                    .id("commit-body-scroll")
                    .h(px(VIEW_HEIGHT_PX))
                    .w_full()
                    .p(px(8.))
                    .overflow_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().w_full().child(TextAreaElement { input: cx.entity() })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::MultiLineState;

    #[test]
    fn lines_split_on_newlines() {
        let state = MultiLineState::new("one\ntwo\nthree");
        assert_eq!(state.lines(), vec!["one", "two", "three"]);
        assert_eq!(state.line_starts(), vec![0, 4, 8]);
        let trailing = MultiLineState::new("one\n");
        assert_eq!(trailing.lines(), vec!["one", ""]);
    }

    #[test]
    fn paste_preserves_newlines_but_normalizes_endings() {
        let mut state = MultiLineState::new("");
        state.paste("a\r\nb\rc\n\nd");
        assert_eq!(state.text(), "a\nb\nc\n\nd");
        assert_eq!(state.lines().len(), 5);
    }

    #[test]
    fn insert_splits_and_backspace_merges_lines() {
        let mut state = MultiLineState::new("abcd");
        state.move_to(2);
        state.insert_str("\n");
        assert_eq!(state.lines(), vec!["ab", "cd"]);
        state.backspace();
        assert_eq!(state.text(), "abcd");
        assert_eq!(state.cursor(), 2);
    }

    #[test]
    fn home_and_end_are_per_line() {
        let mut state = MultiLineState::new("first line\nsecond");
        state.move_to(15);
        state.home();
        assert_eq!(state.cursor(), 11);
        state.end();
        assert_eq!(state.cursor(), 17);
        state.select_home();
        assert_eq!(state.selection_range(), 11..17);
    }

    #[test]
    fn up_down_keep_grapheme_column() {
        let mut state = MultiLineState::new("abcd\nxy\nwxyz");
        state.move_to(3);
        state.move_down();
        assert_eq!(state.cursor(), 7);
        state.move_down();
        assert_eq!(state.cursor(), 11);
        state.move_up();
        assert_eq!(state.cursor(), 7);
    }

    #[test]
    fn up_down_clamp_to_short_line_and_remember_column() {
        let mut state = MultiLineState::new("abcd\nx\nwxyz");
        state.move_to(3);
        state.move_down();
        assert_eq!(state.cursor(), 6);
        state.move_down();
        assert_eq!(state.cursor(), 10);
    }

    #[test]
    fn select_down_extends_selection() {
        let mut state = MultiLineState::new("ab\ncd\nef");
        state.move_to(1);
        state.select_down();
        assert_eq!(state.selection_range(), 1..4);
        state.select_down();
        assert_eq!(state.selection_range(), 1..7);
    }

    #[test]
    fn word_movement_crosses_lines() {
        let mut state = MultiLineState::new("one two\nthree four");
        state.move_word_left();
        assert_eq!(state.cursor(), 14);
        state.move_word_left();
        assert_eq!(state.cursor(), 8);
        state.move_word_left();
        assert_eq!(state.cursor(), 4);
    }

    #[test]
    fn grapheme_backspace_on_second_line() {
        let mut state = MultiLineState::new("ab\ne\u{0301}x");
        state.backspace();
        assert_eq!(state.text(), "ab\ne\u{0301}");
        state.backspace();
        assert_eq!(state.text(), "ab\n");
        state.backspace();
        assert_eq!(state.text(), "ab");
    }

    #[test]
    fn offset_round_trips_line_col() {
        let state = MultiLineState::new("ab\ncde\nf");
        assert_eq!(state.line_col_of(5), (1, 2));
        assert_eq!(state.offset_at(1, 2), 5);
        assert_eq!(state.offset_at(1, 99), 6);
        assert_eq!(state.offset_at(9, 0), 7);
    }

    #[test]
    fn mouse_y_maps_to_line_index_without_panicking() {
        // Regression test: the previous i32 clamp upper bound
        // (`usize::MAX as i32 - 1` == -2) panicked on every click that
        // reached the conversion.
        assert_eq!(super::line_index_for_y(-10., 20., 3), 0);
        assert_eq!(super::line_index_for_y(0., 20., 3), 0);
        assert_eq!(super::line_index_for_y(19.9, 20., 3), 0);
        assert_eq!(super::line_index_for_y(20., 20., 3), 1);
        assert_eq!(super::line_index_for_y(39.9, 20., 3), 1);
        assert_eq!(super::line_index_for_y(10_000., 20., 3), 2);
        assert_eq!(super::line_index_for_y(10., 0., 3), 0);
        assert_eq!(super::line_index_for_y(10., 20., 0), 0);
    }

    #[test]
    fn replace_selection_spanning_lines() {
        let mut state = MultiLineState::new("keep\nold\nkeep");
        state.move_to(5);
        state.select_down();
        assert_eq!(state.selection_range(), 5..9);
        state.insert_str("new\ntext");
        assert_eq!(state.text(), "keep\nnew\ntextkeep");
    }
}
