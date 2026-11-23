//! A single-line text input with caret, mouse selection, drag-select, word-wise
//! movement, clipboard, horizontal scrolling and IME composition.
//!
//! Adapted from the `input.rs` example shipped with GPUI (Apache-2.0), with these changes:
//! word movement and word delete, shift+Home/End, horizontal scrolling for long links,
//! a read-only mode, paste collapsing whitespace so a pasted list stays on one line,
//! and events so the app can react to Enter / edits / paste.

use std::ops::Range;

use gpui::{
    actions, div, fill, point, prelude::*, px, rgb, rgba, size, App, Bounds, ClipboardItem,
    Context, CursorStyle, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine, SharedString, Style,
    TextRun, UTF16Selection, UnderlineStyle, Window,
};
use unicode_segmentation::*;

use crate::util;

actions!(
    ytgrab_text_input,
    [
        Backspace,
        Delete,
        DeleteWord,
        DeleteWordBack,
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
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Submit,
        Undo,
        Redo,
    ]
);

pub const CONTEXT: &str = "YtgrabInput";

/// Register the key bindings once at startup.
pub fn bind_keys(cx: &mut App) {
    let ctx = Some(CONTEXT);
    let mut keys = vec![
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("shift-home", SelectHome, ctx),
        KeyBinding::new("shift-end", SelectEnd, ctx),
        KeyBinding::new("enter", Submit, ctx),
        KeyBinding::new("ctrl-z", Undo, ctx),
        KeyBinding::new("ctrl-y", Redo, ctx),
        KeyBinding::new("ctrl-shift-z", Redo, ctx),
    ];
    if cfg!(target_os = "macos") {
        keys.extend([
            KeyBinding::new("cmd-a", SelectAll, ctx),
            KeyBinding::new("cmd-v", Paste, ctx),
            KeyBinding::new("cmd-c", Copy, ctx),
            KeyBinding::new("cmd-x", Cut, ctx),
            KeyBinding::new("alt-left", WordLeft, ctx),
            KeyBinding::new("alt-right", WordRight, ctx),
            KeyBinding::new("alt-shift-left", SelectWordLeft, ctx),
            KeyBinding::new("alt-shift-right", SelectWordRight, ctx),
            KeyBinding::new("alt-backspace", DeleteWordBack, ctx),
            KeyBinding::new("alt-delete", DeleteWord, ctx),
            KeyBinding::new("cmd-left", Home, ctx),
            KeyBinding::new("cmd-right", End, ctx),
            KeyBinding::new("cmd-shift-left", SelectHome, ctx),
            KeyBinding::new("cmd-shift-right", SelectEnd, ctx),
            KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, ctx),
        ]);
    } else {
        keys.extend([
            KeyBinding::new("ctrl-a", SelectAll, ctx),
            KeyBinding::new("ctrl-v", Paste, ctx),
            KeyBinding::new("ctrl-c", Copy, ctx),
            KeyBinding::new("ctrl-x", Cut, ctx),
            KeyBinding::new("shift-insert", Paste, ctx),
            KeyBinding::new("ctrl-left", WordLeft, ctx),
            KeyBinding::new("ctrl-right", WordRight, ctx),
            KeyBinding::new("ctrl-shift-left", SelectWordLeft, ctx),
            KeyBinding::new("ctrl-shift-right", SelectWordRight, ctx),
            KeyBinding::new("ctrl-backspace", DeleteWordBack, ctx),
            KeyBinding::new("ctrl-delete", DeleteWord, ctx),
        ]);
    }
    cx.bind_keys(keys);
}

pub enum InputEvent {
    /// Enter was pressed.
    Submit,
    /// The text changed (typing, delete, paste, cut, IME).
    Changed,
    /// Text was pasted from the clipboard (emitted after `Changed`).
    Pasted,
}

pub struct TextInput {
    pub focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    scroll_x: Pixels,
    /// When false the text can be selected and copied but not edited.
    pub enabled: bool,
    steps: Steps,
    /// Set while an undo/redo is being applied, so it does not become a new undo step.
    replaying: bool,
}

/// One text plus the caret that went with it.
type Snapshot = (SharedString, Range<usize>);

/// Undo history: a stack of snapshots, newest last, with the redo stack that an undo fills and
/// any new edit clears.
#[derive(Default)]
struct Steps {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// When the last snapshot was taken, to decide whether an edit joins the previous one.
    last_edit: Option<std::time::Instant>,
}

impl Steps {
    /// Number of edits kept. A link field never holds enough text to need more.
    const LIMIT: usize = 100;

    /// Remember `text` before it is replaced. An edit joins the previous step when it is typing
    /// (no selection) that follows another keystroke within half a second, so Ctrl+Z takes back
    /// a burst of typing instead of one character.
    fn record(&mut self, text: &SharedString, selection: &Range<usize>, coalesce: bool) {
        let now = std::time::Instant::now();
        let joins = coalesce
            && selection.is_empty()
            && self
                .last_edit
                .is_some_and(|t| now.duration_since(t) < std::time::Duration::from_millis(500));
        self.last_edit = Some(now);
        self.redo.clear();
        if joins && !self.undo.is_empty() {
            return;
        }
        self.undo.push((text.clone(), selection.clone()));
        if self.undo.len() > Self::LIMIT {
            self.undo.remove(0);
        }
    }

    /// Swap `current` for the newest snapshot, stashing `current` for redo.
    fn undo(&mut self, current: Snapshot) -> Option<Snapshot> {
        let snapshot = self.undo.pop()?;
        self.redo.push(current);
        self.last_edit = None;
        Some(snapshot)
    }

    /// Swap `current` for the newest redo snapshot, stashing `current` for undo.
    fn redo(&mut self, current: Snapshot) -> Option<Snapshot> {
        let snapshot = self.redo.pop()?;
        self.undo.push(current);
        self.last_edit = None;
        Some(snapshot)
    }

    fn forget(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.last_edit = None;
    }
}

impl EventEmitter<InputEvent> for TextInput {}

impl TextInput {
    pub fn new(cx: &mut Context<Self>, placeholder: &str) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.to_string().into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            scroll_x: px(0.),
            enabled: true,
            steps: Steps::default(),
            replaying: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    /// Replace everything (whitespace collapsed to single spaces); caret goes to the end.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = collapse(text);
        // A programmatic change is not something Ctrl+Z should walk back into — after a link is
        // submitted the field is cleared, and undo must not resurrect the submitted one.
        self.steps.forget();
        self.selected_range = text.len()..text.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.content = text.into();
        self.scroll_x = px(0.);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    // ── movement ──

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(util::prev_word(&self.content, self.cursor_offset()), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(util::next_word(&self.content, self.cursor_offset()), cx);
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(util::prev_word(&self.content, self.cursor_offset()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(util::next_word(&self.content, self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx)
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    // ── editing ──

    /// Keep the state an undo would return to.
    fn snapshot(&mut self, coalesce: bool) {
        if !self.replaying {
            self.steps.record(&self.content, &self.selected_range, coalesce);
        }
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let current = (self.content.clone(), self.selected_range.clone());
        if let Some((text, selection)) = self.steps.undo(current) {
            self.restore(text, selection, window, cx);
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let current = (self.content.clone(), self.selected_range.clone());
        if let Some((text, selection)) = self.steps.redo(current) {
            self.restore(text, selection, window, cx);
        }
    }

    fn restore(&mut self, text: SharedString, selection: Range<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.replaying = true;
        let end = text.len();
        self.content = text;
        self.selected_range = selection.start.min(end)..selection.end.min(end);
        self.selection_reversed = false;
        self.marked_range = None;
        self.scroll_x = px(0.);
        self.replaying = false;
        let _ = window;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete_word(&mut self, _: &DeleteWord, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(util::next_word(&self.content, self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete_word_back(&mut self, _: &DeleteWordBack, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(util::prev_word(&self.content, self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Submit);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &collapse(&text), window, cx);
            cx.emit(InputEvent::Pasted);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.enabled && !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    // ── mouse ──

    fn on_mouse_down(&mut self, event: &MouseDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = true;
        if event.click_count >= 2 {
            // double-click selects the word, triple-click everything
            if event.click_count >= 3 {
                self.selected_range = 0..self.content.len();
            } else {
                let at = self.index_for_mouse_position(event.position);
                let start = util::prev_word(&self.content, util::next_word(&self.content, at));
                let end = util::next_word(&self.content, start);
                self.selected_range = start..end;
            }
            self.selection_reversed = false;
            cx.notify();
        } else if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _w: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    // ── helpers ──

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        line.closest_index_for_x(position.x - bounds.left() + self.scroll_x)
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn clamp_range(&self, range: Range<usize>) -> Range<usize> {
        let start = range.start.min(self.content.len());
        start..range.end.clamp(start, self.content.len())
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

/// Newlines and runs of whitespace become single spaces, so a pasted list of links
/// stays readable on the one-line field and `split_urls` still separates them.
fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        // The IME can quote a range we have since shortened; slicing past the end would panic.
        let range = self.clamp_range(range);

        // links never contain control characters; keep the field on one line
        let new_text: String = new_text.chars().filter(|c| !c.is_control()).collect();
        // Typing joins the previous step; a replacement of a selection starts a new one.
        let typing = !new_text.is_empty() && range.is_empty();
        self.snapshot(typing);

        self.content =
            (self.content[0..range.start].to_owned() + &new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let range = self.clamp_range(range);

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            // The callback's range is relative to the text that was just inserted, which begins
            // at `range.start`. Offsetting by `range.end` instead lands the caret past the end
            // of the composed text whenever IME replaces a non-empty selection.
            .map(|new_range| range.start + new_range.start..range.start + new_range.end)
            .unwrap_or_else(|| {
                let at = range.start + new_text.len();
                at..at
            });
        self.selection_reversed = false;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start) - self.scroll_x,
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end) - self.scroll_x,
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout.index_for_x(point.x - line_point.x + self.scroll_x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

// ───────────────────────────── drawing ─────────────────────────────

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
    scroll_x: Pixels,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), rgb(0x6c7086).into())
        } else {
            (content, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref() {
            vec![
                TextRun { len: marked_range.start, ..run.clone() },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun { len: display_text.len() - marked_range.end, ..run },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(display_text, font_size, &runs, None);

        // Keep the caret inside the box: scroll horizontally when the link is longer.
        let width = bounds.size.width;
        let margin = px(10.);
        let cursor_pos = line.x_for_index(cursor);
        let mut scroll_x = input.scroll_x;
        if cursor_pos - scroll_x > width - margin {
            scroll_x = cursor_pos - width + margin;
        }
        if cursor_pos - scroll_x < px(0.) {
            scroll_x = cursor_pos;
        }
        if line.width <= width || scroll_x < px(0.) {
            scroll_x = px(0.);
        }

        let origin_x = bounds.left() - scroll_x;
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(origin_x + cursor_pos, bounds.top()),
                        size(px(1.5), bounds.bottom() - bounds.top()),
                    ),
                    rgb(0xcba6f7),
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(origin_x + line.x_for_index(selected_range.start), bounds.top()),
                        point(origin_x + line.x_for_index(selected_range.end), bounds.bottom()),
                    ),
                    rgba(0xcba6f755),
                )),
                None,
            )
        };
        PrepaintState { line: Some(line), cursor, selection, scroll_x }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection)
        }
        let line = prepaint.line.take().unwrap();
        let origin = point(bounds.origin.x - prepaint.scroll_x, bounds.origin.y);
        line.paint(origin, window.line_height(), window, cx).unwrap();

        if focus_handle.is_focused(window) && self.input.read(cx).enabled {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        let scroll_x = prepaint.scroll_x;
        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
            input.scroll_x = scroll_x;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word))
            .on_action(cx.listener(Self::delete_word_back))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .line_height(px(20.))
            .text_size(px(15.))
            .child(
                div()
                    .h(px(20.))
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    fn snap(text: &str, caret: usize) -> Snapshot {
        (text.to_string().into(), caret..caret)
    }

    #[test]
    fn typing_coalesces_into_one_undo_step() {
        let mut steps = Steps::default();
        // Three keystrokes in the same burst: only the first records.
        steps.record(&"a".to_string().into(), &(1..1), true);
        steps.record(&"ab".to_string().into(), &(2..2), true);
        steps.record(&"abc".to_string().into(), &(3..3), true);
        assert_eq!(steps.undo.len(), 1);

        let back = steps.undo(snap("abcd", 4)).expect("undo returns the first step");
        assert_eq!(back.0, "a");
        assert_eq!(back.1, 1..1);
    }

    #[test]
    fn a_pause_starts_a_new_step() {
        let mut steps = Steps::default();
        steps.record(&"a".to_string().into(), &(1..1), true);
        sleep(Duration::from_millis(600));
        steps.record(&"ab".to_string().into(), &(2..2), true);
        assert_eq!(steps.undo.len(), 2);
    }

    #[test]
    fn replacing_a_selection_never_coalesces() {
        let mut steps = Steps::default();
        steps.record(&"abc".to_string().into(), &(0..3), false);
        steps.record(&"xy".to_string().into(), &(2..2), false);
        assert_eq!(steps.undo.len(), 2);
    }

    #[test]
    fn undo_and_redo_round_trip() {
        let mut steps = Steps::default();
        steps.record(&"".to_string().into(), &(0..0), false);
        let undone = steps.undo(snap("link", 4)).expect("undo");
        assert_eq!(undone.0, "");
        let redone = steps.redo(undone).expect("redo");
        assert_eq!(redone.0, "link");
        assert_eq!(redone.1, 4..4);
    }

    #[test]
    fn a_new_edit_clears_redo() {
        let mut steps = Steps::default();
        steps.record(&"one".to_string().into(), &(3..3), false);
        let undone = steps.undo(snap("one2", 4)).expect("undo");
        assert_eq!(undone.0, "one");
        steps.record(&"".to_string().into(), &(0..0), false);
        assert!(steps.redo(snap("", 0)).is_none());
    }

    #[test]
    fn the_history_is_bounded() {
        let mut steps = Steps::default();
        for i in 0..(Steps::LIMIT + 20) {
            steps.record(&format!("{i}").into(), &(1..1), false);
        }
        assert_eq!(steps.undo.len(), Steps::LIMIT);
        // The oldest entries are the ones dropped.
        assert_eq!(steps.undo.first().unwrap().0, "20");
    }

    #[test]
    fn undo_on_an_empty_history_does_nothing() {
        let mut steps = Steps::default();
        assert!(steps.undo(snap("x", 1)).is_none());
    }
}
