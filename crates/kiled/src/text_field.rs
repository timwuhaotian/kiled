//! A one-line text field with IME, for the Quick Open box, the find bar and Settings.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, Hsla,
    InspectorElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, PaintQuad, Pixels,
    Point, ShapedLine, SharedString, Style, Subscription, TextRun, UTF16Selection, UnderlineStyle,
    Window, actions, div, fill, point, prelude::*, px, relative, size,
};
use kiled_core::text::is_word_char;

use crate::{editor as e, theme::Theme};

actions!(
    text_field,
    [
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteToStart,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        SelectLeft,
        SelectRight,
        Home,
        End,
        SelectToHome,
        SelectToEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Confirm,
        Cancel
    ]
);

/// Editing keys; fixed, and live only while a field has focus.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("TextField");
    vec![
        KeyBinding::new("backspace", Backspace, cx),
        KeyBinding::new("shift-backspace", Backspace, cx),
        KeyBinding::new("delete", Delete, cx),
        KeyBinding::new("alt-backspace", DeleteWordLeft, cx),
        KeyBinding::new("cmd-backspace", DeleteToStart, cx),
        KeyBinding::new("left", Left, cx),
        KeyBinding::new("right", Right, cx),
        KeyBinding::new("alt-left", WordLeft, cx),
        KeyBinding::new("alt-right", WordRight, cx),
        KeyBinding::new("alt-shift-left", SelectWordLeft, cx),
        KeyBinding::new("alt-shift-right", SelectWordRight, cx),
        KeyBinding::new("shift-left", SelectLeft, cx),
        KeyBinding::new("shift-right", SelectRight, cx),
        KeyBinding::new("home", Home, cx),
        KeyBinding::new("cmd-left", Home, cx),
        KeyBinding::new("ctrl-a", Home, cx),
        KeyBinding::new("end", End, cx),
        KeyBinding::new("cmd-right", End, cx),
        KeyBinding::new("ctrl-e", End, cx),
        KeyBinding::new("shift-home", SelectToHome, cx),
        KeyBinding::new("cmd-shift-left", SelectToHome, cx),
        KeyBinding::new("shift-end", SelectToEnd, cx),
        KeyBinding::new("cmd-shift-right", SelectToEnd, cx),
        KeyBinding::new("cmd-a", SelectAll, cx),
        KeyBinding::new("cmd-c", Copy, cx),
        KeyBinding::new("cmd-x", Cut, cx),
        KeyBinding::new("cmd-v", Paste, cx),
        // The Edit menu's own actions, so its Undo and Redo reach the field too.
        KeyBinding::new("cmd-z", e::Undo, cx),
        KeyBinding::new("cmd-shift-z", e::Redo, cx),
        KeyBinding::new("enter", Confirm, cx),
        KeyBinding::new("escape", Cancel, cx),
    ]
}

/// What a field tells its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldEvent {
    /// The text changed (typing, pasting, deleting).
    Changed(SharedString),
    /// Enter; or, for a field that commits on blur, focus left after an edit.
    Confirmed(SharedString),
    /// Escape. A field that commits on blur has gone back to its last confirmed text.
    Cancelled,
    /// Focus left without a confirmation.
    Blurred,
}

/// Text and selection in UTF-8 byte offsets on char boundaries. No GPUI types, so it is
/// unit-tested; the IME speaks UTF-16, converted at the edge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Buffer {
    text: String,
    anchor: usize,
    head: usize,
    /// IME preedit.
    marked: Option<Range<usize>>,
}

impl Buffer {
    /// All of `text`, selected.
    fn new(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            anchor: 0,
            head: text.len(),
            marked: None,
        }
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    fn prev(&self, offset: usize) -> usize {
        self.text[..offset]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self, offset: usize) -> usize {
        self.text[offset..]
            .chars()
            .next()
            .map_or(self.text.len(), |ch| offset + ch.len_utf8())
    }

    fn word_left(&self, offset: usize) -> usize {
        let before = &self.text[..offset];
        let trimmed = before.trim_end_matches(|ch: char| !is_word_char(ch));
        trimmed
            .char_indices()
            .rev()
            .find(|(_, ch)| !is_word_char(*ch))
            .map_or(0, |(index, ch)| index + ch.len_utf8())
    }

    fn word_right(&self, offset: usize) -> usize {
        let after = &self.text[offset..];
        let skipped = after.len() - after.trim_start_matches(|ch: char| !is_word_char(ch)).len();
        let rest = &after[skipped..];
        let word = rest
            .find(|ch: char| !is_word_char(ch))
            .unwrap_or(rest.len());
        offset + skipped + word
    }

    /// The word around `offset`, as a double-click selects it: a run of word chars, else
    /// the one char there.
    fn word_at(&self, offset: usize) -> Range<usize> {
        let start = self.text[..offset]
            .char_indices()
            .rev()
            .take_while(|(_, ch)| is_word_char(*ch))
            .last()
            .map_or(offset, |(index, _)| index);
        let end = offset
            + self.text[offset..]
                .find(|ch: char| !is_word_char(ch))
                .unwrap_or(self.text.len() - offset);
        if start == end {
            offset..self.next(offset)
        } else {
            start..end
        }
    }

    fn move_to(&mut self, offset: usize, extend: bool) {
        self.head = offset;
        if !extend {
            self.anchor = offset;
        }
    }

    fn left(&mut self) {
        let selection = self.selection();
        let to = if selection.is_empty() {
            self.prev(self.head)
        } else {
            selection.start
        };
        self.move_to(to, false);
    }

    fn right(&mut self) {
        let selection = self.selection();
        let to = if selection.is_empty() {
            self.next(self.head)
        } else {
            selection.end
        };
        self.move_to(to, false);
    }

    fn delete_back_to(&mut self, to: usize) {
        if self.selection().is_empty() {
            self.anchor = to;
        }
        self.replace(None, "");
    }

    fn backspace(&mut self) {
        self.delete_back_to(self.prev(self.head));
    }

    fn delete(&mut self) {
        if self.selection().is_empty() {
            self.head = self.next(self.head);
        }
        self.replace(None, "");
    }

    /// Replaces `range` (else the preedit, else the selection); the caret lands after it.
    fn replace(&mut self, range: Option<Range<usize>>, new: &str) {
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        self.text.replace_range(range.clone(), new);
        self.move_to(range.start + new.len(), false);
        self.marked = None;
    }

    /// IME preedit: replaces like [`Self::replace`], marks `new`, and selects `selected`
    /// (byte offsets within `new`).
    fn mark(&mut self, range: Option<Range<usize>>, new: &str, selected: Option<Range<usize>>) {
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        self.text.replace_range(range.clone(), new);
        let start = range.start;
        self.marked = (!new.is_empty()).then(|| start..start + new.len());
        let selected = selected.unwrap_or(new.len()..new.len());
        self.anchor = start + selected.start;
        self.head = start + selected.end;
    }

    fn to_utf16(&self, offset: usize) -> usize {
        self.text
            .get(..offset)
            .unwrap_or(&self.text)
            .encode_utf16()
            .count()
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.to_utf16(range.start)..self.to_utf16(range.end)
    }

    /// Clamped and ordered: the IME's ranges are not trusted to fit.
    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let (a, b) = (
            byte_offset(&self.text, range.start),
            byte_offset(&self.text, range.end),
        );
        a.min(b)..a.max(b)
    }
}

/// Typing (or deleting) this soon after the last, without moving the caret, undoes as one,
/// as in the editor.
const COALESCE_WITHIN: Duration = Duration::from_millis(1500);

/// Undo keeps at most this many steps, dropping the oldest.
const UNDO_ENTRIES: usize = 1000;

/// What an edit was, for grouping undo steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    Typing,
    Deleting,
    /// Pastes, cuts, word deletions: each its own step.
    Other,
}

/// The text and selection an undo step goes back to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    text: String,
    anchor: usize,
    head: usize,
}

impl Snapshot {
    fn of(buffer: &Buffer) -> Self {
        Self {
            text: buffer.text.clone(),
            anchor: buffer.anchor,
            head: buffer.head,
        }
    }

    fn restore(self, buffer: &mut Buffer) {
        *buffer = Buffer {
            text: self.text,
            anchor: self.anchor,
            head: self.head,
            marked: None,
        };
    }
}

#[derive(Debug)]
struct UndoEntry {
    before: Snapshot,
    /// Selection right after the step, so the next edit can tell it continues the run.
    after: (usize, usize),
    kind: EditKind,
    at: Instant,
    /// Nothing more joins this step: it is where an undo or redo landed, and typing there
    /// coalescing into it would make the text before the undo unreachable.
    sealed: bool,
}

/// The field's undo and redo, whole-text snapshots: a field holds one short line.
#[derive(Debug, Default)]
struct History {
    undo: Vec<UndoEntry>,
    redo: Vec<Snapshot>,
}

impl History {
    /// Records an edit from `before` to `buffer`. Like the editor, a run of typing or of
    /// deleting is one step, broken by a caret move, a pause, or typing a word's first
    /// char after whitespace.
    fn record(&mut self, before: Snapshot, buffer: &Buffer, kind: EditKind, now: Instant) {
        self.redo.clear();
        let after = (buffer.anchor, buffer.head);
        // Typing goes in where the selection was.
        let start = before.anchor.min(before.head);
        let starts_word = kind == EditKind::Typing
            && buffer
                .text
                .get(start..)
                .and_then(|typed| typed.chars().next())
                .is_some_and(|ch| !ch.is_whitespace())
            && before
                .text
                .get(..start)
                .and_then(|typed| typed.chars().next_back())
                .is_some_and(char::is_whitespace);
        if let Some(last) = self.undo.last_mut()
            && !last.sealed
            && kind != EditKind::Other
            && last.kind == kind
            && last.after == (before.anchor, before.head)
            && !starts_word
            && now.duration_since(last.at) < COALESCE_WITHIN
        {
            last.after = after;
            last.at = now;
            return;
        }
        self.undo.push(UndoEntry {
            before,
            after,
            kind,
            at: now,
            sealed: false,
        });
        if self.undo.len() > UNDO_ENTRIES {
            self.undo.remove(0);
        }
    }

    /// Steps `buffer` back one step; false if there was none.
    fn undo(&mut self, buffer: &mut Buffer) -> bool {
        let Some(entry) = self.undo.pop() else {
            return false;
        };
        self.redo.push(Snapshot::of(buffer));
        entry.before.restore(buffer);
        self.seal();
        true
    }

    /// Steps `buffer` forward again; false if there was nothing undone.
    fn redo(&mut self, buffer: &mut Buffer) -> bool {
        let Some(snapshot) = self.redo.pop() else {
            return false;
        };
        self.undo.push(UndoEntry {
            before: Snapshot::of(buffer),
            after: (snapshot.anchor, snapshot.head),
            kind: EditKind::Other,
            at: Instant::now(),
            sealed: true,
        });
        snapshot.restore(buffer);
        true
    }

    /// Ends the step on top, so the next edit is a step of its own.
    fn seal(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.sealed = true;
        }
    }
}

/// `text` without control characters: a field is one line, and a ⌃-key no binding took can
/// arrive from the system as text (`\x1f`).
fn printable(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains(char::is_control) {
        text.chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>()
            .into()
    } else {
        text.into()
    }
}

/// Pasted text as one line: each line break, `\r\n` included, becomes one space.
fn one_line(text: &str) -> String {
    text.replace("\r\n", "\n").replace(['\r', '\n'], " ")
}

/// UTF-8 offset of the char at UTF-16 offset `utf16` in `text`, clamped to its end.
fn byte_offset(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units >= utf16 {
            return index;
        }
        units += ch.len_utf16();
    }
    text.len()
}

/// Where the text was last painted, for clicks and the IME candidate window.
struct Layout {
    line: ShapedLine,
    bounds: Bounds<Pixels>,
    /// Horizontal scroll that keeps the caret visible.
    scroll: Pixels,
}

pub struct TextField {
    focus_handle: FocusHandle,
    buffer: Buffer,
    /// Text as last confirmed (or set); Escape returns to it when committing on blur.
    confirmed: String,
    /// Settings' fields: leaving the field confirms an edit, Escape reverts it.
    commit_on_blur: bool,
    placeholder: SharedString,
    layout: Option<Layout>,
    history: History,
    /// The text and selection before the IME's preedit began: what undoing its commit
    /// goes back to.
    preedit_base: Option<Snapshot>,
    _blur: Subscription,
}

impl EventEmitter<FieldEvent> for TextField {}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextField {
    /// A field holding `text`, all selected.
    pub fn new(text: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let blur = cx.on_blur(&focus_handle, window, |this, _, cx| this.blurred(cx));
        Self {
            focus_handle,
            buffer: Buffer::new(text),
            confirmed: text.to_owned(),
            commit_on_blur: false,
            placeholder: SharedString::default(),
            layout: None,
            history: History::default(),
            preedit_base: None,
            _blur: blur,
        }
    }

    /// Leaving the field confirms an edit, and Escape reverts it, as in Settings.
    #[must_use]
    pub fn committing_on_blur(mut self) -> Self {
        self.commit_on_blur = true;
        self
    }

    /// Makes the field a Tab stop, for windows that move focus with Tab, as Settings does.
    #[must_use]
    pub fn in_tab_order(mut self) -> Self {
        self.focus_handle = self.focus_handle.tab_stop(true);
        self
    }

    /// Shown, dimmed, while the field is empty.
    #[must_use]
    pub fn with_placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn text(&self) -> &str {
        &self.buffer.text
    }

    /// Replaces the text, all selected, without emitting. Undo starts over from it.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buffer = Buffer::new(text);
        self.history = History::default();
        self.preedit_base = None;
        text.clone_into(&mut self.confirmed);
        cx.notify();
    }

    /// Replaces the text with the caret at its end, without emitting and without an undo
    /// step: what a box opens with (the palette's `>`), which undo can't take away.
    pub fn start_with(&mut self, text: &str, cx: &mut Context<Self>) {
        self.set_text(text, cx);
        self.buffer.move_to(text.len(), false);
    }

    /// Replaces the text with the caret at its end, as if typed: emits `Changed`.
    pub fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.edit(EditKind::Other, cx, |buffer| {
            *buffer = Buffer::new(text);
            buffer.move_to(text.len(), false);
        });
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.buffer.anchor = 0;
        self.buffer.head = self.buffer.text.len();
        cx.notify();
    }

    /// Applies `f`, an edit that leaves no preedit, records it for undo and reports it.
    fn edit(&mut self, kind: EditKind, cx: &mut Context<Self>, f: impl FnOnce(&mut Buffer)) {
        let before = self.buffer.text.clone();
        let preedit = self.buffer.marked.is_some();
        // A committed preedit undoes back to before it began, not to its last letter.
        let base = self
            .preedit_base
            .take()
            .unwrap_or_else(|| Snapshot::of(&self.buffer));
        f(&mut self.buffer);
        if base.text != self.buffer.text {
            self.history
                .record(base, &self.buffer, kind, Instant::now());
        }
        // A preedit changes the text without `Changed` (it isn't typed yet), so committing
        // one reports the text even when the commit matches the preedit letter for letter.
        if self.buffer.text != before || (preedit && self.buffer.marked.is_none()) {
            cx.emit(FieldEvent::Changed(self.buffer.text.clone().into()));
        }
        cx.notify();
    }

    /// Undo (`undo`) or redo, reported as an edit. Waits while the IME composes: the
    /// preedit is the IME's until it commits.
    fn step_history(&mut self, undo: bool, cx: &mut Context<Self>) {
        if self.buffer.marked.is_some() {
            return;
        }
        let stepped = if undo {
            self.history.undo(&mut self.buffer)
        } else {
            self.history.redo(&mut self.buffer)
        };
        if stepped {
            cx.emit(FieldEvent::Changed(self.buffer.text.clone().into()));
            cx.notify();
        }
    }

    fn caret(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Buffer)) {
        f(&mut self.buffer);
        cx.notify();
    }

    fn blurred(&mut self, cx: &mut Context<Self>) {
        // Leaving keeps the preedit as typed text.
        self.edit(EditKind::Typing, cx, |buffer| buffer.marked = None);
        if self.commit_on_blur && self.buffer.text != self.confirmed {
            self.confirm(&Confirm, cx);
        } else {
            cx.emit(FieldEvent::Blurred);
        }
        cx.notify();
    }

    fn confirm(&mut self, _: &Confirm, cx: &mut Context<Self>) {
        self.confirmed.clone_from(&self.buffer.text);
        cx.emit(FieldEvent::Confirmed(self.confirmed.clone().into()));
    }

    fn cancel(&mut self, _: &Cancel, cx: &mut Context<Self>) {
        if self.commit_on_blur {
            self.buffer = Buffer::new(&self.confirmed);
        }
        cx.emit(FieldEvent::Cancelled);
        cx.notify();
    }

    fn copy(&mut self, _: &Copy, cx: &mut Context<Self>) {
        let selection = self.buffer.selection();
        if !selection.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.buffer.text[selection].to_owned(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, cx: &mut Context<Self>) {
        self.copy(&Copy, cx);
        self.edit(EditKind::Other, cx, |buffer| buffer.replace(None, ""));
    }

    fn paste(&mut self, _: &Paste, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let line = one_line(&text);
            self.edit(EditKind::Other, cx, |buffer| buffer.replace(None, &line));
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keep the click from reaching what is beneath.
        cx.stop_propagation();
        window.focus(&self.focus_handle);
        // A click ends a composition, keeping its preedit as typed text, as in the editor.
        if self.buffer.marked.is_some() {
            self.edit(EditKind::Typing, cx, |buffer| buffer.marked = None);
        }
        if let Some(layout) = &self.layout {
            let x = event.position.x - layout.bounds.left() + layout.scroll;
            let offset = layout.line.closest_index_for_x(x);
            self.clicked(offset, event.click_count, event.modifiers.shift, cx);
        }
    }

    /// A click at `offset`: places the caret (extends with ⇧), selects the word on a
    /// double-click and everything on a triple-click.
    fn clicked(&mut self, offset: usize, click_count: usize, extend: bool, cx: &mut Context<Self>) {
        self.caret(cx, |buffer| match click_count {
            2 => {
                let word = buffer.word_at(offset);
                buffer.move_to(word.start, false);
                buffer.move_to(word.end, true);
            }
            3.. => {
                buffer.move_to(0, false);
                buffer.move_to(buffer.text.len(), true);
            }
            _ => buffer.move_to(offset, extend),
        });
    }
}

impl Render for TextField {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("TextField")
            .track_focus(&self.focus_handle)
            .w_full()
            .overflow_hidden()
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(|this, _: &Backspace, _, cx| {
                this.edit(EditKind::Deleting, cx, Buffer::backspace);
            }))
            .on_action(cx.listener(|this, _: &Delete, _, cx| {
                this.edit(EditKind::Deleting, cx, Buffer::delete);
            }))
            .on_action(cx.listener(|this, _: &DeleteWordLeft, _, cx| {
                this.edit(EditKind::Other, cx, |b| {
                    b.delete_back_to(b.word_left(b.head));
                });
            }))
            .on_action(cx.listener(|this, _: &DeleteToStart, _, cx| {
                this.edit(EditKind::Other, cx, |b| b.delete_back_to(0));
            }))
            .on_action(cx.listener(|this, _: &Left, _, cx| this.caret(cx, Buffer::left)))
            .on_action(cx.listener(|this, _: &Right, _, cx| this.caret(cx, Buffer::right)))
            .on_action(cx.listener(|this, _: &WordLeft, _, cx| {
                this.caret(cx, |b| b.move_to(b.word_left(b.head), false));
            }))
            .on_action(cx.listener(|this, _: &WordRight, _, cx| {
                this.caret(cx, |b| b.move_to(b.word_right(b.head), false));
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, _, cx| {
                this.caret(cx, |b| b.move_to(b.word_left(b.head), true));
            }))
            .on_action(cx.listener(|this, _: &SelectWordRight, _, cx| {
                this.caret(cx, |b| b.move_to(b.word_right(b.head), true));
            }))
            .on_action(cx.listener(|this, _: &SelectLeft, _, cx| {
                this.caret(cx, |b| b.move_to(b.prev(b.head), true));
            }))
            .on_action(cx.listener(|this, _: &SelectRight, _, cx| {
                this.caret(cx, |b| b.move_to(b.next(b.head), true));
            }))
            .on_action(cx.listener(|this, _: &Home, _, cx| this.caret(cx, |b| b.move_to(0, false))))
            .on_action(cx.listener(|this, _: &End, _, cx| {
                this.caret(cx, |b| b.move_to(b.text.len(), false));
            }))
            .on_action(cx.listener(|this, _: &SelectToHome, _, cx| {
                this.caret(cx, |b| b.move_to(0, true));
            }))
            .on_action(cx.listener(|this, _: &SelectToEnd, _, cx| {
                this.caret(cx, |b| b.move_to(b.text.len(), true));
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, action, _, cx| this.copy(action, cx)))
            .on_action(cx.listener(|this, action, _, cx| this.cut(action, cx)))
            .on_action(cx.listener(|this, action, _, cx| this.paste(action, cx)))
            // The Edit menu sends the editor's actions; while a field has focus they are
            // the field's, so the menu works in the find bar, Quick Open, rename and
            // Settings.
            .on_action(cx.listener(|this, _: &e::Undo, _, cx| this.step_history(true, cx)))
            .on_action(cx.listener(|this, _: &e::Redo, _, cx| this.step_history(false, cx)))
            .on_action(cx.listener(|this, _: &e::Cut, _, cx| this.cut(&Cut, cx)))
            .on_action(cx.listener(|this, _: &e::Copy, _, cx| this.copy(&Copy, cx)))
            .on_action(cx.listener(|this, _: &e::Paste, _, cx| this.paste(&Paste, cx)))
            .on_action(cx.listener(|this, _: &e::SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, action, _, cx| this.confirm(action, cx)))
            .on_action(cx.listener(|this, action, _, cx| this.cancel(action, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .child(FieldElement { field: cx.entity() })
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.buffer.range_from_utf16(&range);
        actual.replace(self.buffer.range_to_utf16(&range));
        Some(self.buffer.text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.buffer.range_to_utf16(&self.buffer.selection()),
            reversed: self.buffer.head < self.buffer.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.buffer
            .marked
            .as_ref()
            .map(|range| self.buffer.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // The IME keeps the preedit as it stands: a commit like any other.
        self.edit(EditKind::Typing, cx, |buffer| buffer.marked = None);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let typed = printable(text);
        // Only control characters: nothing typed, and the selection stays.
        if typed.is_empty() && !text.is_empty() {
            return;
        }
        let range = range.map(|range| self.buffer.range_from_utf16(&range));
        self.edit(EditKind::Typing, cx, |buffer| buffer.replace(range, &typed));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let marked = printable(text);
        if marked.is_empty() && !text.is_empty() {
            return;
        }
        // The IME's selection counts the text as sent; dropped characters shift it.
        let selected = if marked.len() == text.len() {
            selected.map(|sel| byte_offset(text, sel.start)..byte_offset(text, sel.end))
        } else {
            None
        };
        let text = marked.as_ref();
        let range = range.map(|range| self.buffer.range_from_utf16(&range));
        if self.buffer.marked.is_none() {
            self.preedit_base = Some(Snapshot::of(&self.buffer));
        }
        self.caret(cx, |buffer| buffer.mark(range, text, selected));
        // An emptied preedit is a composition given up: nothing to undo.
        if self.buffer.marked.is_none() {
            self.preedit_base = None;
        }
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let range = self.buffer.range_from_utf16(&range);
        let left = layout.bounds.left() - layout.scroll;
        Some(Bounds::from_corners(
            point(
                left + layout.line.x_for_index(range.start),
                layout.bounds.top(),
            ),
            point(
                left + layout.line.x_for_index(range.end),
                layout.bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        let x = position.x - layout.bounds.left() + layout.scroll;
        let index = layout.line.index_for_x(x)?;
        Some(self.buffer.to_utf16(index))
    }
}

/// Shapes and paints the text, preedit underline, selection and caret, and registers the
/// field as the window's input handler while it has focus.
struct FieldElement {
    field: Entity<TextField>,
}

struct Prepainted {
    line: ShapedLine,
    scroll: Pixels,
    selection: Option<PaintQuad>,
    caret: Option<PaintQuad>,
}

impl IntoElement for FieldElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

fn run(len: usize, font: gpui::Font, color: Hsla) -> TextRun {
    TextRun {
        len,
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

impl Element for FieldElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = Style {
            size: size(relative(1.).into(), window.line_height().into()),
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let theme = cx.global::<Theme>();
        let field = self.field.read(cx);
        let buffer = &field.buffer;
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        if buffer.text.is_empty() {
            let placeholder = field.placeholder.clone();
            let runs = [run(placeholder.len(), style.font(), theme.muted)];
            let line = window
                .text_system()
                .shape_line(placeholder, font_size, &runs, None);
            let caret = fill(
                Bounds::new(bounds.origin, size(px(1.5), bounds.size.height)),
                theme.accent,
            );
            return Prepainted {
                line,
                scroll: px(0.),
                selection: None,
                caret: Some(caret),
            };
        }
        let base = run(buffer.text.len(), style.font(), style.color);
        let runs: Vec<TextRun> = match &buffer.marked {
            None => vec![base],
            Some(marked) => [
                TextRun {
                    len: marked.start,
                    ..base.clone()
                },
                TextRun {
                    len: marked.len(),
                    underline: Some(UnderlineStyle {
                        color: Some(base.color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..base.clone()
                },
                TextRun {
                    len: buffer.text.len() - marked.end,
                    ..base
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect(),
        };
        let line =
            window
                .text_system()
                .shape_line(buffer.text.clone().into(), font_size, &runs, None);

        let caret_x = line.x_for_index(buffer.head);
        let scroll = (caret_x - bounds.size.width + px(2.)).max(px(0.));
        let x = |index| bounds.left() + line.x_for_index(index) - scroll;
        let selected = buffer.selection();
        let selection = (!selected.is_empty()).then(|| {
            fill(
                Bounds::from_corners(
                    point(x(selected.start), bounds.top()),
                    point(x(selected.end), bounds.bottom()),
                ),
                theme.selection,
            )
        });
        let caret = selected.is_empty().then(|| {
            fill(
                Bounds::new(
                    point(x(buffer.head), bounds.top()),
                    size(px(1.5), bounds.size.height),
                ),
                theme.accent,
            )
        });
        Prepainted {
            line,
            scroll,
            selection,
            caret,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        prepainted: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.field.read(cx).focus_handle.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.field.clone()),
            cx,
        );
        let focused = focus.is_focused(window);
        if focused && let Some(selection) = prepainted.selection.take() {
            window.paint_quad(selection);
        }
        let origin = point(bounds.left() - prepainted.scroll, bounds.top());
        let _ = prepainted
            .line
            .paint(origin, window.line_height(), window, cx);
        if focused && let Some(caret) = prepainted.caret.take() {
            window.paint_quad(caret);
        }
        let empty = self.field.read(cx).buffer.text.is_empty();
        let layout = Layout {
            line: if empty {
                ShapedLine::default()
            } else {
                prepainted.line.clone()
            },
            bounds,
            scroll: prepainted.scroll,
        };
        self.field
            .update(cx, |field, _| field.layout = Some(layout));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caret_at(text: &str, offset: usize) -> Buffer {
        let mut buffer = Buffer::new(text);
        buffer.move_to(offset, false);
        buffer
    }

    #[test]
    fn new_should_select_all() {
        assert_eq!(Buffer::new("标签").selection(), 0..6);
    }

    #[test]
    fn typing_should_replace_the_selection() {
        let mut buffer = Buffer::new("shell");
        buffer.replace(None, "build");
        assert_eq!((buffer.text.as_str(), buffer.selection()), ("build", 5..5));
    }

    #[test]
    fn backspace_should_remove_one_wide_char() {
        let mut buffer = caret_at("构建", 6);
        buffer.backspace();
        assert_eq!((buffer.text.as_str(), buffer.head), ("构", 3));
    }

    #[test]
    fn word_motions_should_skip_to_word_edges() {
        let buffer = caret_at("foo.bar baz", 0);
        assert_eq!(
            (
                buffer.word_right(0),
                buffer.word_right(3),
                buffer.word_left(11)
            ),
            (3, 7, 8)
        );
    }

    #[test]
    fn utf16_offsets_should_map_to_char_boundaries() {
        // "a" is 1 unit, "😀" is 2, "中" is 1.
        let buffer = Buffer::new("a😀中");
        assert_eq!(buffer.range_from_utf16(&(1..3)), 1..5);
        assert_eq!(buffer.to_utf16(5), 3);
    }

    #[test]
    fn preedit_should_be_marked_then_committed() {
        let mut buffer = caret_at("x", 1);
        buffer.mark(None, "zhong", None);
        assert_eq!(buffer.marked, Some(1..6));
        buffer.replace(None, "中");
        assert_eq!((buffer.text.as_str(), buffer.marked), ("x中", None));
    }

    #[test]
    fn pasted_crlf_should_become_one_space() {
        assert_eq!(one_line("a\r\nb\nc\rd"), "a b c d");
    }

    #[gpui::test]
    fn an_ime_commit_should_emit_changed(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let window = cx.add_window(|window, cx| TextField::new("", window, cx));
        let field = window.root(cx).unwrap();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = events.clone();
        cx.update(|cx| {
            cx.subscribe(&field, move |_, event: &FieldEvent, _| {
                seen.borrow_mut().push(event.clone());
            })
            .detach();
        });
        window
            .update(cx, |field, window, cx| {
                // Latin text through an IME: the commit is the preedit, unchanged.
                field.replace_and_mark_text_in_range(None, "ab", None, window, cx);
                field.replace_text_in_range(None, "ab", window, cx);
                field.replace_and_mark_text_in_range(None, "c", None, window, cx);
                field.unmark_text(window, cx);
            })
            .unwrap();
        assert_eq!(
            *events.borrow(),
            [
                FieldEvent::Changed("ab".into()),
                FieldEvent::Changed("abc".into())
            ]
        );
    }
    #[test]
    fn typing_should_undo_a_word_at_a_time() {
        let mut buffer = Buffer::new("");
        let mut history = History::default();
        let now = Instant::now();
        for ch in ["a", "b", " ", "c", "d"] {
            let before = Snapshot::of(&buffer);
            buffer.replace(None, ch);
            history.record(before, &buffer, EditKind::Typing, now);
        }
        assert!(history.undo(&mut buffer));
        assert_eq!(buffer.text, "ab ");
        assert!(history.undo(&mut buffer));
        assert_eq!(buffer.text, "");
        assert!(!history.undo(&mut buffer));
        assert!(history.redo(&mut buffer));
        assert_eq!((buffer.text.as_str(), buffer.head), ("ab ", 3));
    }

    #[test]
    fn a_caret_move_should_end_a_typing_run() {
        let mut buffer = Buffer::new("");
        let mut history = History::default();
        let now = Instant::now();
        let before = Snapshot::of(&buffer);
        buffer.replace(None, "ab");
        history.record(before, &buffer, EditKind::Typing, now);
        buffer.move_to(0, false);
        let before = Snapshot::of(&buffer);
        buffer.replace(None, "x");
        history.record(before, &buffer, EditKind::Typing, now);
        assert!(history.undo(&mut buffer));
        assert_eq!(buffer.text, "ab");
    }

    #[test]
    fn word_at_should_find_the_word_or_the_char() {
        let buffer = Buffer::new("foo_bar.baz  qux");
        assert_eq!(
            (buffer.word_at(2), buffer.word_at(12), buffer.word_at(16)),
            (0..7, 12..13, 13..16)
        );
    }

    fn field_window(text: &str, cx: &mut gpui::TestAppContext) -> gpui::WindowHandle<TextField> {
        cx.update(|cx| {
            cx.set_global(crate::theme::Theme::default());
            cx.bind_keys(bindings());
        });
        let text = text.to_owned();
        let window = cx.add_window(move |window, cx| {
            let field = TextField::new(&text, window, cx);
            window.focus(&field.focus_handle);
            field
        });
        cx.run_until_parked();
        window
    }

    fn text_of(window: gpui::WindowHandle<TextField>, cx: &mut gpui::TestAppContext) -> String {
        window
            .update(cx, |field, _, _| field.text().to_owned())
            .unwrap()
    }

    #[gpui::test]
    fn cmd_z_should_undo_typing_and_cmd_shift_z_redo_it(cx: &mut gpui::TestAppContext) {
        let window = field_window("", cx);
        cx.simulate_input(window.into(), "abc");
        cx.simulate_keystrokes(window.into(), "backspace");
        cx.simulate_keystrokes(window.into(), "cmd-z");
        assert_eq!(text_of(window, cx), "abc");
        cx.simulate_keystrokes(window.into(), "cmd-z");
        assert_eq!(text_of(window, cx), "");
        cx.simulate_keystrokes(window.into(), "cmd-shift-z");
        assert_eq!(text_of(window, cx), "abc");
    }

    #[gpui::test]
    fn typing_right_after_an_undo_should_be_a_step_of_its_own(cx: &mut gpui::TestAppContext) {
        let window = field_window("", cx);
        cx.simulate_input(window.into(), "ab");
        cx.simulate_keystrokes(window.into(), "backspace cmd-z");
        assert_eq!(text_of(window, cx), "ab");
        // Within the coalescing pause, at the caret the typing run ended on.
        cx.simulate_input(window.into(), "c");
        cx.simulate_keystrokes(window.into(), "cmd-z");
        assert_eq!(text_of(window, cx), "ab");
    }

    #[gpui::test]
    fn control_characters_should_not_be_typed(cx: &mut gpui::TestAppContext) {
        let window = field_window("ab", cx);
        window
            .update(cx, |field, window, cx| {
                // An unbound ⌃-key, as the system may send it: the selection stays.
                field.replace_text_in_range(None, "\u{1f}", window, cx);
                assert_eq!(field.buffer.selection(), 0..2);
                field.select_all(cx);
                field.replace_text_in_range(None, "x\ty\u{7f}", window, cx);
                field.replace_and_mark_text_in_range(None, "\u{1f}", None, window, cx);
                field.replace_and_mark_text_in_range(None, "z\u{1}", None, window, cx);
                field.unmark_text(window, cx);
            })
            .unwrap();
        assert_eq!(text_of(window, cx), "xyz");
    }

    #[gpui::test]
    fn start_with_should_not_be_undoable(cx: &mut gpui::TestAppContext) {
        let window = field_window("", cx);
        window
            .update(cx, |field, _, cx| field.start_with(">", cx))
            .unwrap();
        cx.simulate_input(window.into(), "a");
        cx.simulate_keystrokes(window.into(), "cmd-z");
        assert_eq!(text_of(window, cx), ">");
        cx.simulate_keystrokes(window.into(), "cmd-z");
        assert_eq!(text_of(window, cx), ">");
    }

    #[gpui::test]
    fn the_edit_menus_actions_should_work_in_a_field(cx: &mut gpui::TestAppContext) {
        let window = field_window("one two", cx);
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("three".into())));
        // As the menu sends them: the editor's actions, to whatever has focus.
        cx.dispatch_action(window.into(), e::SelectAll);
        cx.dispatch_action(window.into(), e::Paste);
        assert_eq!(text_of(window, cx), "three");
        cx.dispatch_action(window.into(), e::Undo);
        assert_eq!(text_of(window, cx), "one two");
        cx.dispatch_action(window.into(), e::Redo);
        cx.dispatch_action(window.into(), e::SelectAll);
        cx.dispatch_action(window.into(), e::Copy);
        cx.dispatch_action(window.into(), e::Cut);
        assert_eq!(text_of(window, cx), "");
        let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some("three"));
    }

    #[gpui::test]
    fn shift_alt_arrows_should_select_by_word(cx: &mut gpui::TestAppContext) {
        let window = field_window("foo bar", cx);
        cx.simulate_keystrokes(window.into(), "end alt-shift-left");
        let selection = window
            .update(cx, |field, _, _| field.buffer.selection())
            .unwrap();
        assert_eq!(selection, 4..7);
        cx.simulate_keystrokes(window.into(), "home alt-shift-right");
        let selection = window
            .update(cx, |field, _, _| field.buffer.selection())
            .unwrap();
        assert_eq!(selection, 0..3);
    }

    #[gpui::test]
    fn a_double_click_should_select_the_word(cx: &mut gpui::TestAppContext) {
        let window = field_window("foo bar", cx);
        let selection = window
            .update(cx, |field, _, cx| {
                field.clicked(5, 2, false, cx);
                field.buffer.selection()
            })
            .unwrap();
        assert_eq!(selection, 4..7);
    }

    #[gpui::test]
    fn a_click_should_commit_the_preedit(cx: &mut gpui::TestAppContext) {
        let window = field_window("", cx);
        let marked = window
            .update(cx, |field, window, cx| {
                field.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
                field.mouse_down(&MouseDownEvent::default(), window, cx);
                field.buffer.marked.clone()
            })
            .unwrap();
        assert_eq!((marked, text_of(window, cx)), (None, "zhong".to_owned()));
        // Undoing the committed composition goes back to before it began.
        cx.simulate_keystrokes(window.into(), "cmd-z");
        assert_eq!(text_of(window, cx), "");
    }
}
