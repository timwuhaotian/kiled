//! A document: its text and selections, undo and redo, its syntax tree, the language server's
//! diagnostics, and the log of changes the server hasn't been sent yet (DESIGN.md §4).
//!
//! Every edit goes through [`Document::transact`], so undo, syntax, diagnostics and the
//! server can't disagree about what the text is.

use std::{
    collections::VecDeque,
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use ropey::Rope;

use crate::{
    edit::{self, Bias, Change, len_chars},
    language::{Highlight, Language},
    selection::{Selection, Selections},
    syntax::Syntax,
    text::{self, Indent, LineEnding},
};

/// Above this size a file opens as plain text, without syntax or a language server: a parse
/// that long would stall typing.
pub const SYNTAX_LIMIT: usize = 8 * 1024 * 1024;

/// A line longer than this (chars) turns syntax off for the whole document while it is there,
/// as VS Code does: minified files are one huge line, and highlighting or reparsing it would
/// stall every frame and keystroke.
pub const LONG_LINE: usize = 20_000;

/// Highlights reach this many chars past each side of the columns in view, so a long line is
/// only highlighted around what is on screen.
const HIGHLIGHT_MARGIN: usize = 256;

/// Spans worked out for one view, kept until the text or the view changes: repaints that
/// change neither (the cursor blinking, a selection moving) don't run the query again.
#[derive(Debug)]
struct HighlightCache {
    generation: u64,
    lines: Range<usize>,
    cols: Range<usize>,
    tab: usize,
    spans: Arc<[(Range<usize>, Highlight)]>,
}

/// Typing (or deleting) this soon after the last, without moving the cursor, undoes as one.
const COALESCE_WITHIN: Duration = Duration::from_millis(1500);

/// Undo keeps at most this many steps, dropping the oldest: a long session can't grow it
/// without bound.
const UNDO_ENTRIES: usize = 10_000;

/// Undo keeps at most this much changed text (bytes, both directions), dropping the oldest
/// steps; the newest is kept whatever its size.
const UNDO_BYTES: usize = 64 * 1024 * 1024;

/// At most this many anchors are kept, the oldest dropped first: a caller that never
/// releases its anchors can't grow the table (and the work every edit does on it) forever.
const MAX_ANCHORS: usize = 4096;

/// A place in the text that moves with edits: see [`Document::anchor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AnchorId(u64);

/// What an edit was, for grouping undo steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    /// Typed text.
    Typing,
    /// Backspace and Delete.
    Deleting,
    /// Anything else: always its own undo step.
    Other,
}

/// A place as a language server counts: line, and UTF-16 code units into it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Position {
    /// Zero-based line.
    pub line: u32,
    /// UTF-16 code units from the line's start.
    pub character: u32,
}

/// A change as a language server applies it: in order, each against the text as the
/// previous one left it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspChange {
    /// Start of the replaced text.
    pub start: Position,
    /// End of the replaced text.
    pub end: Position,
    /// What replaces it.
    pub text: String,
}

/// How bad a diagnostic is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Error.
    Error,
    /// Warning.
    Warning,
    /// Information.
    Information,
    /// Hint.
    Hint,
}

/// A language server's report about part of the text, kept in place as the text changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Chars it is about.
    pub range: Range<usize>,
    /// How bad it is.
    pub severity: Severity,
    /// What it says.
    pub message: String,
    /// Who says it (`rustc`, `ts`).
    pub source: Option<String>,
}

/// `offset` as a language server position.
#[must_use]
pub fn position_of(rope: &Rope, offset: usize) -> Position {
    let offset = offset.min(rope.len_chars());
    let line = rope.char_to_line(offset);
    let start = rope.line_to_char(line);
    let character = rope.char_to_utf16_cu(offset) - rope.char_to_utf16_cu(start);
    Position {
        line: u32::try_from(line).unwrap_or(u32::MAX),
        character: u32::try_from(character).unwrap_or(u32::MAX),
    }
}

/// The char offset of a language server position, clamped into the text: a line past the
/// end is the end, a character past its line is the line's end.
#[must_use]
pub fn offset_of(rope: &Rope, position: Position) -> usize {
    let line = position.line as usize;
    if line >= rope.len_lines() {
        return rope.len_chars();
    }
    let start = rope.line_to_char(line);
    let end = text::line_end(rope, line);
    let units = (rope.char_to_utf16_cu(start) + position.character as usize)
        .min(rope.char_to_utf16_cu(end));
    rope.utf16_cu_to_char(units).clamp(start, end)
}

/// `text` without its BOM, and whether it had one.
fn strip_bom(text: &str) -> (&str, bool) {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => (rest, true),
        None => (text, false),
    }
}

/// Whether any line is longer than [`LONG_LINE`] chars. Halves the lines until a run of
/// them is short enough as a whole, so it costs about one lookup per [`LONG_LINE`] chars of
/// text, not one per line: cheap enough to run after every edit.
fn has_long_line(rope: &Rope) -> bool {
    let mut runs = Vec::new();
    runs.push(0..rope.len_lines());
    while let Some(lines) = runs.pop() {
        let chars = rope.line_to_char(lines.end) - rope.line_to_char(lines.start);
        if chars <= LONG_LINE {
            continue;
        }
        if lines.len() == 1 {
            if text::line_len(rope, lines.start) > LONG_LINE {
                return true;
            }
            continue;
        }
        let middle = lines.start + lines.len() / 2;
        runs.push(lines.start..middle);
        runs.push(middle..lines.end);
    }
    false
}

/// The chars of `line` (its char range, without the break) worth highlighting for display
/// columns `cols`: those in view and [`HIGHLIGHT_MARGIN`] either side. A short line is all
/// of it, without walking it.
fn column_window(rope: &Rope, line: Range<usize>, cols: &Range<usize>, tab: usize) -> Range<usize> {
    if line.len() <= cols.end + HIGHLIGHT_MARGIN && cols.start <= HIGHLIGHT_MARGIN {
        return line;
    }
    let mut col = 0;
    let mut first = None;
    let mut end = line.end;
    for (index, ch) in rope.slice(line.clone()).chars().enumerate() {
        if col >= cols.end {
            end = line.start + index;
            break;
        }
        let width = text::char_width(ch, col, tab);
        if first.is_none() && col + width > cols.start {
            first = Some(line.start + index);
        }
        col += width;
    }
    let first = first.unwrap_or(end);
    first.saturating_sub(HIGHLIGHT_MARGIN).max(line.start)..(end + HIGHLIGHT_MARGIN).min(line.end)
}

/// A bracket or quote pair the editor closed itself: where its opener and closer are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AutoPair {
    open: usize,
    close: usize,
}

/// Changes that undo or redo together.
#[derive(Debug)]
struct Step {
    forward: Vec<Change>,
    inverse: Vec<Change>,
}

impl Step {
    /// The text it holds, for the undo size cap.
    fn bytes(&self) -> usize {
        self.forward
            .iter()
            .chain(&self.inverse)
            .map(|change| change.text.len())
            .sum()
    }
}

/// How the file was: its line ending, whether it has a BOM, and whether its line breaks
/// were mixed.
type Format = (LineEnding, bool, bool);

/// What `selections` cost to keep in undo: a thousand cursors on a step held twice weigh
/// as much as the text they type.
fn selections_bytes(selections: &Selections) -> usize {
    selections.len() * std::mem::size_of::<Selection>()
}

/// One undo step: the changes, and the selections on either side of them.
#[derive(Debug)]
struct Entry {
    steps: Vec<Step>,
    /// What its steps and selections hold, for the undo size cap.
    bytes: usize,
    /// A reload's file format before and after it, which undo and redo put back.
    formats: Option<[Format; 2]>,
    before: Selections,
    after: Selections,
    kind: EditKind,
    at: Instant,
    revision_before: u64,
    revision_after: u64,
}

/// A text being edited.
#[derive(Debug)]
pub struct Document {
    rope: Rope,
    selections: Selections,
    line_ending: LineEnding,
    bom: bool,
    indent: Indent,
    language: Option<&'static Language>,
    syntax: Option<Syntax>,
    undo: VecDeque<Entry>,
    /// What the undo entries hold, kept under [`UNDO_BYTES`].
    undo_bytes: usize,
    redo: Vec<Entry>,
    /// Which state of the text this is: each edit makes a new one, undo and redo go back to
    /// theirs. The document is dirty while it differs from the saved one.
    revision: u64,
    saved: u64,
    next_revision: u64,
    lsp_log: Vec<LspChange>,
    diagnostics: Vec<Diagnostic>,
    /// Places handed out by [`Self::anchor`], sorted by offset, moved by every edit.
    anchors: Vec<(AnchorId, usize)>,
    next_anchor: u64,
    /// Pairs whose closer the editor typed itself after the opener (sorted by closer): only
    /// these closers are typed over or deleted with their opener, as VS Code's
    /// `autoClosingOvertype` and `autoClosingDelete` ("auto") have it. A pair stops counting
    /// once either char is edited, or once no cursor is inside it (see
    /// [`Self::keep_pairs_around_cursors`]).
    auto_pairs: Vec<AutoPair>,
    /// IME preedit: in the text, but in neither the undo history nor the server's log until
    /// it is committed.
    marked: Option<Range<usize>>,
    /// The file's line breaks were mixed or had a lone `\r` when last read.
    mixed: bool,
    /// Syntax is off because a line is over [`LONG_LINE`]; it comes back when none is.
    long_lines: bool,
    /// Bumped whenever the text or the tree changes, unlike `revision`, which undo reuses
    /// and a preedit doesn't move: what the highlight cache is keyed by.
    generation: u64,
    highlight_cache: Option<HighlightCache>,
    /// How many times the highlight query has run, for tests of the cache.
    #[cfg(test)]
    highlight_queries: usize,
}

impl Document {
    /// A document holding `text` as read from a file: its line ending and BOM are noted and
    /// taken out, and its indentation detected (else `fallback`).
    #[must_use]
    pub fn new(text: &str, language: Option<&'static Language>, fallback: Indent) -> Self {
        let (text, bom) = strip_bom(text);
        let text::Normalized {
            text,
            ending: line_ending,
            mixed,
        } = text::normalize_reporting(text);
        let rope = Rope::from(text);
        let indent = text::detect_indent(&rope.slice(..), fallback);
        let mut this = Self {
            rope,
            selections: Selections::default(),
            line_ending,
            bom,
            indent,
            language: None,
            syntax: None,
            undo: VecDeque::new(),
            undo_bytes: 0,
            redo: Vec::new(),
            revision: 0,
            saved: 0,
            next_revision: 1,
            lsp_log: Vec::new(),
            diagnostics: Vec::new(),
            anchors: Vec::new(),
            next_anchor: 0,
            auto_pairs: Vec::new(),
            marked: None,
            mixed,
            long_lines: false,
            generation: 0,
            highlight_cache: None,
            #[cfg(test)]
            highlight_queries: 0,
        };
        this.set_language(language);
        this
    }

    /// The text.
    #[must_use]
    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    /// The text as a file holds it: the original line ending and BOM back in place.
    #[must_use]
    pub fn text_for_save(&self) -> String {
        let mut out = String::with_capacity(self.rope.len_bytes() + 3);
        if self.bom {
            out.push('\u{feff}');
        }
        for chunk in self.rope.chunks() {
            match self.line_ending {
                LineEnding::Lf => out.push_str(chunk),
                LineEnding::Crlf => out.push_str(&chunk.replace('\n', "\r\n")),
            }
        }
        out
    }

    /// Every selection.
    #[must_use]
    pub fn selections(&self) -> &Selections {
        &self.selections
    }

    /// Moves the selections without editing; clamped into the text.
    pub fn set_selections(&mut self, mut selections: Selections) {
        let len = self.rope.len_chars();
        selections.map(|selection| Selection {
            anchor: selection.anchor.min(len),
            head: selection.head.min(len),
            ..*selection
        });
        self.selections = selections;
        self.keep_pairs_around_cursors();
    }

    /// VS Code's rule for forgetting auto-closed pairs: one is kept only while every
    /// selection is empty and some cursor is inside it (after the opener, up to and on the
    /// closer), so Enter between `{}` keeps it across lines, but Home, a click elsewhere or
    /// selecting text makes its closer just text. Each cursor of a multi-cursor edit keeps
    /// its own pair.
    fn keep_pairs_around_cursors(&mut self) {
        if self.auto_pairs.is_empty() {
            return;
        }
        let all = self.selections.as_slice();
        if all.iter().any(|selection| !selection.is_empty()) {
            self.auto_pairs.clear();
            return;
        }
        // All empty, sorted and apart: the heads are sorted, so the first cursor past the
        // opener is the only one to check.
        let len = self.rope.len_chars();
        self.auto_pairs.retain(|pair| {
            let first_after = all.partition_point(|selection| selection.head <= pair.open);
            pair.close < len
                && all
                    .get(first_after)
                    .is_some_and(|selection| selection.head <= pair.close)
        });
    }

    /// The closers the editor typed itself and still tracks (offsets, sorted): the ones
    /// typing the closer steps over and Backspace deletes with their opener.
    #[must_use]
    pub fn auto_closers(&self) -> Vec<usize> {
        self.auto_pairs.iter().map(|pair| pair.close).collect()
    }

    /// Whether the char at `offset` is a closer the editor typed itself.
    #[must_use]
    pub fn is_auto_closer(&self, offset: usize) -> bool {
        self.auto_pair_at(offset).is_ok()
    }

    fn auto_pair_at(&self, close: usize) -> Result<usize, usize> {
        self.auto_pairs
            .binary_search_by_key(&close, |pair| pair.close)
    }

    /// Notes the chars at `offsets` as closers the editor just typed itself, each right
    /// after its opener.
    pub fn track_auto_closers(&mut self, offsets: impl IntoIterator<Item = usize>) {
        let len = self.rope.len_chars();
        for close in offsets {
            if close == 0 || close >= len {
                continue;
            }
            if let Err(index) = self.auto_pair_at(close) {
                let open = close - 1;
                self.auto_pairs.insert(index, AutoPair { open, close });
            }
        }
        self.keep_pairs_around_cursors();
    }

    /// Stops tracking the closer at `offset`: it was typed over.
    pub fn untrack_auto_closer(&mut self, offset: usize) {
        if let Ok(index) = self.auto_pair_at(offset) {
            self.auto_pairs.remove(index);
        }
    }

    /// A handle on `offset` (clamped into the text) that follows the text through every
    /// later edit, undo and redo, as diagnostics do: text inserted right at it goes before it
    /// (it sticks to the char after it), and when the text around it is replaced it goes to
    /// the end of the replacement (for a deletion, where the text was). [`Self::resolve`]
    /// says where it is now. Release it when done; past [`MAX_ANCHORS`] the oldest go.
    pub fn anchor(&mut self, offset: usize) -> AnchorId {
        let id = AnchorId(self.next_anchor);
        self.next_anchor += 1;
        let offset = offset.min(self.rope.len_chars());
        if self.anchors.len() >= MAX_ANCHORS
            && let Some(oldest) = self
                .anchors
                .iter()
                .enumerate()
                .min_by_key(|(_, (id, _))| *id)
                .map(|(index, _)| index)
        {
            self.anchors.remove(oldest);
        }
        let at = self.anchors.partition_point(|(_, other)| *other <= offset);
        self.anchors.insert(at, (id, offset));
        id
    }

    /// Where `anchor` is now; `None` once it was released, or dropped as one of the oldest
    /// past [`MAX_ANCHORS`].
    #[must_use]
    pub fn resolve(&self, anchor: AnchorId) -> Option<usize> {
        self.anchors
            .iter()
            .find(|(id, _)| *id == anchor)
            .map(|(_, offset)| *offset)
    }

    /// Forgets `anchor`; resolving it gives `None` from now on.
    pub fn release(&mut self, anchor: AnchorId) {
        self.anchors.retain(|(id, _)| *id != anchor);
    }

    /// Saved with.
    #[must_use]
    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    /// The file's line breaks were mixed (CRLF and LF), or it had a lone `\r`, when it was
    /// last read: they are all saved as [`Self::line_ending`] now.
    #[must_use]
    pub fn had_mixed_endings(&self) -> bool {
        self.mixed
    }

    /// How it indents.
    #[must_use]
    pub fn indent(&self) -> Indent {
        self.indent
    }

    /// Its language, if Kiled knows it.
    #[must_use]
    pub fn language(&self) -> Option<&'static Language> {
        self.language
    }

    /// Changes the language (e.g. after Save As), parsing the text again.
    pub fn set_language(&mut self, language: Option<&'static Language>) {
        self.language = language;
        self.generation += 1;
        let small = self.rope.len_bytes() <= SYNTAX_LIMIT;
        self.long_lines = language.is_some() && small && has_long_line(&self.rope);
        self.syntax = language
            .filter(|_| small && !self.long_lines)
            .and_then(|language| Syntax::new(language, &self.rope));
    }

    /// Whether syntax is off because a line is longer than [`LONG_LINE`].
    #[must_use]
    pub fn has_long_lines(&self) -> bool {
        self.long_lines
    }

    /// Whether the text is small enough for syntax and a language server.
    #[must_use]
    pub fn is_large(&self) -> bool {
        self.rope.len_bytes() > SYNTAX_LIMIT
    }

    /// The syntax tree, if the document has one.
    #[must_use]
    pub fn syntax(&self) -> Option<&Syntax> {
        self.syntax.as_ref()
    }

    /// Highlighted spans (bytes) for `lines`.
    pub fn highlights(&mut self, lines: Range<usize>) -> Vec<(Range<usize>, Highlight)> {
        let last = self.rope.len_lines();
        let start = self.rope.line_to_byte(lines.start.min(last));
        let end = self.rope.line_to_byte(lines.end.min(last));
        match &mut self.syntax {
            Some(syntax) => syntax.highlights(&self.rope, start..end),
            None => Vec::new(),
        }
    }

    /// Highlighted spans (bytes) for `lines`, only around display columns `cols` (tabs `tab`
    /// wide) on lines long enough for that to matter: a frame of a minified file highlights
    /// what is on screen, not the whole line. Kept until the text or the arguments change.
    pub fn highlights_in(
        &mut self,
        lines: Range<usize>,
        cols: Range<usize>,
        tab: usize,
    ) -> Arc<[(Range<usize>, Highlight)]> {
        let Some(syntax) = &mut self.syntax else {
            return Arc::from(Vec::new());
        };
        if let Some(cache) = &self.highlight_cache
            && cache.generation == self.generation
            && cache.lines == lines
            && cache.cols == cols
            && cache.tab == tab
        {
            return cache.spans.clone();
        }
        let rope = &self.rope;
        let last = rope.len_lines();
        // Byte ranges to query, a line's run joined to the next when they touch, so short
        // lines make one query as before.
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for line in lines.start.min(last)..lines.end.min(last) {
            let start = rope.line_to_char(line);
            let end = text::line_end(rope, line);
            let window = column_window(rope, start..end, &cols, tab);
            // Up to the next line's start when the window reaches the end, as before.
            let bytes = rope.char_to_byte(window.start)..if window.end == end {
                rope.line_to_byte(line + 1)
            } else {
                rope.char_to_byte(window.end)
            };
            match ranges.last_mut() {
                Some(range) if range.end == bytes.start => range.end = bytes.end,
                _ => ranges.push(bytes),
            }
        }
        let mut spans = Vec::new();
        for range in ranges {
            #[cfg(test)]
            {
                self.highlight_queries += 1;
            }
            spans.extend(syntax.highlights(rope, range));
        }
        let spans: Arc<[(Range<usize>, Highlight)]> = Arc::from(spans);
        self.highlight_cache = Some(HighlightCache {
            generation: self.generation,
            lines,
            cols,
            tab,
            spans: spans.clone(),
        });
        spans
    }

    /// Which state of the text this is; changes with every edit, undo and redo.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Differs from what was last saved (or loaded).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.revision != self.saved
    }

    /// Whether a reply asked for at `revision` still fits the text: nothing has changed since,
    /// and no preedit is in the text, which the server doesn't know about.
    #[must_use]
    pub fn is_current(&self, revision: u64) -> bool {
        self.revision == revision && self.marked.is_none()
    }

    /// The text as it is now was saved.
    pub fn mark_saved(&mut self) {
        self.saved = self.revision;
    }

    /// Edits the text: `changes` apply at once, and `place` says where the selections go,
    /// given the changes (sorted and merged) and the selections before them. Returns
    /// whether anything changed.
    pub fn transact(
        &mut self,
        changes: Vec<Change>,
        kind: EditKind,
        place: impl FnOnce(&[Change], &Selections) -> Selections,
    ) -> bool {
        self.commit_marked();
        self.transact_now(changes, kind, place)
    }

    fn transact_now(
        &mut self,
        changes: Vec<Change>,
        kind: EditKind,
        place: impl FnOnce(&[Change], &Selections) -> Selections,
    ) -> bool {
        let changes = self.normalize_changes(edit::coalesce(changes));
        if changes.is_empty() {
            return false;
        }
        // Undo goes a word at a time: typing a word after whitespace starts a new step, the
        // way VS Code does, so "foo bar" undoes to "foo ".
        let starts_word = kind == EditKind::Typing
            && changes.first().is_some_and(|change| {
                change
                    .text
                    .chars()
                    .next()
                    .is_some_and(|ch| !ch.is_whitespace())
                    && change.range.start > 0
                    && self.rope.char(change.range.start - 1).is_whitespace()
            });
        let before = self.selections.clone();
        let after = place(&changes, &before);
        let inverse = self.apply(&changes, true);
        self.set_selections(after);
        let after = self.selections.clone();
        self.record(
            Step {
                forward: changes,
                inverse,
            },
            before,
            after,
            kind,
            starts_word,
        );
        true
    }

    /// `changes` (coalesced) with their line breaks as `\n`. The text holds `\n` only; a `\r`
    /// from a paste, a formatter or a completion would save as `\r\r\n` in a CRLF file. A
    /// trailing `\r` that lands right before a `\n` (a formatter's minimal edit turning `\n`
    /// into `\r\n`) is half of that one break, so it goes rather than becoming another.
    fn normalize_changes(&self, mut changes: Vec<Change>) -> Vec<Change> {
        for index in 0..changes.len() {
            if !changes[index].text.contains('\r') {
                continue;
            }
            let end = changes[index].range.end;
            let following = match changes.get(index + 1) {
                Some(next) if next.range.start == end => next
                    .text
                    .chars()
                    .next()
                    .or_else(|| self.rope.get_char(next.range.end)),
                _ => self.rope.get_char(end),
            };
            let change = &mut changes[index];
            if following == Some('\n') && change.text.ends_with('\r') {
                change.text.pop();
            }
            if change.text.contains('\r') {
                change.text = text::normalize_breaks(&change.text);
            }
        }
        changes.retain(|change| !change.is_noop());
        changes
    }

    /// Makes `changes` to the text, the tree and the diagnostics; logs them for the server
    /// when `log`. Returns the changes that undo them.
    fn apply(&mut self, changes: &[Change], log: bool) -> Vec<Change> {
        let starts = edit::new_starts(changes);
        let inverse = changes
            .iter()
            .zip(&starts)
            .map(|(change, &start)| Change {
                range: start..start + len_chars(&change.text),
                text: self.rope.slice(change.range.clone()).to_string(),
            })
            .collect();
        self.generation += 1;
        // Last first: each change's offsets are still right when it is made, and the log
        // then reads in order for the server.
        for change in changes.iter().rev() {
            if log {
                self.lsp_log.push(LspChange {
                    start: position_of(&self.rope, change.range.start),
                    end: position_of(&self.rope, change.range.end),
                    text: change.text.clone(),
                });
            }
            if let Some(syntax) = &mut self.syntax {
                syntax.edit(&self.rope, change);
            }
            self.rope.remove(change.range.clone());
            self.rope.insert(change.range.start, &change.text);
        }
        self.update_syntax();
        if !self.diagnostics.is_empty() {
            // Starts are sorted, so they map in one pass; ends mostly are.
            let starts: Vec<usize> = self.diagnostics.iter().map(|d| d.range.start).collect();
            let ends: Vec<usize> = self.diagnostics.iter().map(|d| d.range.end).collect();
            let starts = edit::map_sorted(changes, &starts, Bias::After);
            let ends = edit::map_sorted(changes, &ends, Bias::Before);
            for ((diagnostic, start), end) in self.diagnostics.iter_mut().zip(starts).zip(ends) {
                diagnostic.range = start..end.max(start);
            }
        }
        if !self.anchors.is_empty() {
            // Sorted, and mapping keeps them so, in one pass.
            let offsets: Vec<usize> = self.anchors.iter().map(|(_, offset)| *offset).collect();
            let mapped = edit::map_sorted(changes, &offsets, Bias::After);
            for ((_, offset), mapped) in self.anchors.iter_mut().zip(mapped) {
                *offset = mapped;
            }
        }
        if !self.auto_pairs.is_empty() {
            // A pair a change touches (either char) is no longer the one the editor typed.
            // Changes are sorted and apart, so the one that could cover a char is found by
            // halving; there are only ever a few pairs.
            let touched = |at: usize| {
                let next = changes.partition_point(|change| change.range.end <= at);
                changes
                    .get(next)
                    .is_some_and(|change| change.range.start <= at)
            };
            self.auto_pairs
                .retain(|pair| !touched(pair.open) && !touched(pair.close));
            // Closers are sorted; openers of nested pairs aren't, which only costs speed.
            let opens: Vec<usize> = self.auto_pairs.iter().map(|pair| pair.open).collect();
            let closes: Vec<usize> = self.auto_pairs.iter().map(|pair| pair.close).collect();
            let opens = edit::map_sorted(changes, &opens, Bias::After);
            let closes = edit::map_sorted(changes, &closes, Bias::After);
            for ((pair, open), close) in self.auto_pairs.iter_mut().zip(opens).zip(closes) {
                *pair = AutoPair { open, close };
            }
        }
        inverse
    }

    fn record(
        &mut self,
        step: Step,
        before: Selections,
        after: Selections,
        kind: EditKind,
        starts_word: bool,
    ) {
        let now = Instant::now();
        self.redo.clear();
        let revision = self.next_revision;
        self.next_revision += 1;
        let at_saved = self.revision == self.saved;
        let bytes = step.bytes();
        match self.undo.back_mut() {
            Some(last)
                if kind != EditKind::Other
                    && last.kind == kind
                    && last.after == before
                    && last.revision_after == self.revision
                    && !at_saved
                    && !starts_word
                    && now.duration_since(last.at) < COALESCE_WITHIN =>
            {
                last.steps.push(step);
                let added = bytes + selections_bytes(&after);
                let dropped = selections_bytes(&last.after);
                last.bytes = last.bytes + added - dropped;
                self.undo_bytes = self.undo_bytes + added - dropped;
                last.after = after;
                last.at = now;
                last.revision_after = revision;
            }
            _ => {
                let bytes = bytes + selections_bytes(&before) + selections_bytes(&after);
                self.undo_bytes += bytes;
                self.undo.push_back(Entry {
                    steps: vec![step],
                    bytes,
                    formats: None,
                    before,
                    after,
                    kind,
                    at: now,
                    revision_before: self.revision,
                    revision_after: revision,
                });
            }
        }
        self.revision = revision;
        self.trim_undo(UNDO_ENTRIES, UNDO_BYTES);
    }

    /// Drops the oldest undo steps until at most `entries` hold at most `bytes`, keeping the
    /// newest. If a dropped step led away from the saved text, that text can't come back,
    /// so the document stays dirty, as it should.
    fn trim_undo(&mut self, entries: usize, bytes: usize) {
        while self.undo.len() > 1 && (self.undo.len() > entries || self.undo_bytes > bytes) {
            if let Some(entry) = self.undo.pop_front() {
                self.undo_bytes -= entry.bytes;
            }
        }
    }

    /// Undoes the last step. Returns whether there was one.
    pub fn undo(&mut self) -> bool {
        self.commit_marked();
        let Some(entry) = self.undo.pop_back() else {
            return false;
        };
        self.undo_bytes -= entry.bytes;
        // Tracked pairs the undo touches go in `apply`; the rest stay, so undoing the word
        // typed inside `f(…)` still lets `)` step over.
        for step in entry.steps.iter().rev() {
            self.apply(&step.inverse, true);
        }
        if let Some([(line_ending, bom, mixed), _]) = entry.formats {
            self.line_ending = line_ending;
            self.bom = bom;
            self.mixed = mixed;
        }
        self.set_selections(entry.before.clone());
        self.revision = entry.revision_before;
        self.redo.push(entry);
        true
    }

    /// Redoes the last undone step. Returns whether there was one.
    pub fn redo(&mut self) -> bool {
        self.commit_marked();
        let Some(mut entry) = self.redo.pop() else {
            return false;
        };
        for step in &entry.steps {
            self.apply(&step.forward, true);
        }
        if let Some([_, (line_ending, bom, mixed)]) = entry.formats {
            self.line_ending = line_ending;
            self.bom = bom;
            self.mixed = mixed;
        }
        self.set_selections(entry.after.clone());
        self.revision = entry.revision_after;
        // Typing after a redo starts a step of its own.
        entry.kind = EditKind::Other;
        self.undo_bytes += entry.bytes;
        self.undo.push_back(entry);
        self.trim_undo(UNDO_ENTRIES, UNDO_BYTES);
        true
    }

    /// Brings the tree up to the text after an edit, turning syntax off while a line is over
    /// [`LONG_LINE`] and back on (a full parse) once none is.
    fn update_syntax(&mut self) {
        if self.syntax.is_none() && !self.long_lines {
            return;
        }
        // Checked before parsing, so a huge line pasted in is never parsed.
        self.long_lines = has_long_line(&self.rope);
        match (&mut self.syntax, self.long_lines) {
            (Some(_), true) => self.syntax = None,
            (Some(syntax), false) => syntax.reparse(&self.rope),
            (None, false) => {
                self.syntax = self
                    .language
                    .filter(|_| self.rope.len_bytes() <= SYNTAX_LIMIT)
                    .and_then(|language| Syntax::new(language, &self.rope));
            }
            (None, true) => {}
        }
    }

    /// Replaces the whole text with `text` from disk, as one undoable step, and marks it
    /// saved. Selections stay where they were, as far as the new text reaches. The step holds
    /// only what differs (the text between the common start and end), and the file's line
    /// ending and BOM, so undo saves the old text as it was.
    pub fn reload(&mut self, text: &str) {
        self.commit_marked();
        let (text, bom) = strip_bom(text);
        let text::Normalized {
            text,
            ending: line_ending,
            mixed,
        } = text::normalize_reporting(text);
        let format_before = (self.line_ending, self.bom, self.mixed);
        if self.rope != text.as_str() {
            let len = len_chars(&text);
            let change = self.diff(&text, len);
            let recorded = self.transact_now(vec![change], EditKind::Other, |_, before| {
                let mut after = before.clone();
                after.map(|selection| Selection {
                    anchor: selection.anchor.min(len),
                    head: selection.head.min(len),
                    ..*selection
                });
                after
            });
            if recorded && let Some(entry) = self.undo.back_mut() {
                entry.formats = Some([format_before, (line_ending, bom, mixed)]);
            }
        }
        self.line_ending = line_ending;
        self.bom = bom;
        self.mixed = mixed;
        self.mark_saved();
    }

    /// The one change that turns the text into `text` (`len` chars): what lies between the
    /// start and the end the two have in common.
    fn diff(&self, text: &str, len: usize) -> Change {
        let old_len = self.rope.len_chars();
        let prefix = self
            .rope
            .chars()
            .zip(text.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let mut old_back = self.rope.chars_at(old_len);
        let suffix = std::iter::from_fn(|| old_back.prev())
            .zip(text.chars().rev())
            .take((old_len - prefix).min(len - prefix))
            .take_while(|(a, b)| a == b)
            .count();
        Change {
            range: prefix..old_len - suffix,
            text: text
                .chars()
                .skip(prefix)
                .take(len - prefix - suffix)
                .collect(),
        }
    }

    /// The text as the language server knows it: without the IME's preedit.
    #[must_use]
    pub fn text_for_server(&self) -> Rope {
        let mut rope = self.rope.clone();
        if let Some(marked) = &self.marked {
            rope.remove(marked.clone());
        }
        rope
    }

    /// `offset` in the text as a position in the server's text, which lacks the preedit:
    /// offsets past it shift back, offsets inside it go to its start.
    #[must_use]
    pub fn to_server(&self, offset: usize) -> Position {
        let offset = offset.min(self.rope.len_chars());
        match &self.marked {
            None => position_of(&self.rope, offset),
            Some(marked) => {
                let offset = if offset >= marked.end {
                    offset - marked.len()
                } else {
                    offset.min(marked.start)
                };
                position_of(&self.text_for_server(), offset)
            }
        }
    }

    /// The offset in the text of a position in the server's text, which lacks the preedit:
    /// positions past where it sits skip over it. Clamped as [`offset_of`] clamps.
    #[must_use]
    pub fn from_server(&self, position: Position) -> usize {
        match &self.marked {
            None => offset_of(&self.rope, position),
            Some(marked) => {
                let offset = offset_of(&self.text_for_server(), position);
                if offset > marked.start {
                    offset + marked.len()
                } else {
                    offset
                }
            }
        }
    }

    /// Takes the changes the language server hasn't been sent.
    pub fn take_lsp_changes(&mut self) -> Vec<LspChange> {
        std::mem::take(&mut self.lsp_log)
    }

    /// The language server's latest diagnostics, moved along with the edits since.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Replaces the diagnostics.
    pub fn set_diagnostics(&mut self, mut diagnostics: Vec<Diagnostic>) {
        let len = self.rope.len_chars();
        for diagnostic in &mut diagnostics {
            diagnostic.range.start = diagnostic.range.start.min(len);
            diagnostic.range.end = diagnostic.range.end.min(len).max(diagnostic.range.start);
        }
        diagnostics.sort_by_key(|diagnostic| (diagnostic.range.start, diagnostic.severity));
        self.diagnostics = diagnostics;
    }

    /// The IME preedit, if one is being composed.
    #[must_use]
    pub fn marked(&self) -> Option<Range<usize>> {
        self.marked.clone()
    }

    /// Composes: `text` replaces `range` (else the preedit, else the primary selection) and
    /// is marked as preedit, with `selected` (chars within `text`) selected. Text it replaces
    /// besides the old preedit is deleted as an edit, undoable and sent to the server; the
    /// preedit itself reaches neither until [`Self::commit_marked`].
    pub fn set_marked(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
    ) {
        let len = self.rope.len_chars();
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selections.primary().range());
        let mut range = range.start.min(len)..range.end.min(len);
        // The old preedit goes without a trace, leaving the text undo and the server know.
        if let Some(old) = self.marked.take() {
            self.apply(&[Change::delete(old.clone())], false);
            let outside = |offset: usize| {
                if offset <= old.start {
                    offset
                } else {
                    offset.saturating_sub(old.len()).max(old.start)
                }
            };
            range = outside(range.start)..outside(range.end);
        }
        let primary = self.selections.primary().with_range(range.clone());
        self.set_selections(Selections::single(primary));
        let at = range.start;
        self.transact_now(
            vec![Change::delete(range)],
            EditKind::Typing,
            |_, before| {
                let mut after = before.clone();
                after.map(|selection| selection.moved(at, false));
                after
            },
        );
        // `selected` counts chars of `text` as given: with its breaks made `\n` it is
        // shorter, so the range is counted again in the text that goes in.
        let selected = selected.map(|selected| {
            let normalized = |offset: usize| {
                let prefix: String = text.chars().take(offset).collect();
                len_chars(&text::normalize_breaks(&prefix))
            };
            if text.contains('\r') {
                normalized(selected.start)..normalized(selected.end)
            } else {
                selected
            }
        });
        let text = text::normalize_breaks(text);
        self.apply(&[Change::insert(at, text.as_str())], false);
        let chars = len_chars(&text);
        self.marked = (chars > 0).then(|| at..at + chars);
        let selected = selected.unwrap_or(chars..chars);
        let cursor = Selection {
            anchor: at + selected.start.min(chars),
            head: at + selected.end.min(chars),
            goal: None,
            id: primary.id,
        };
        self.set_selections(Selections::single(cursor));
    }

    /// Types the preedit for real: out of the text without a trace, then in as typing.
    /// Returns whether there was one.
    pub fn commit_marked(&mut self) -> bool {
        let Some(marked) = self.marked.take() else {
            return false;
        };
        let text = self.rope.slice(marked.clone()).to_string();
        self.apply(&[Change::delete(marked.clone())], false);
        let primary = *self.selections.primary();
        self.selections = Selections::single(Selection {
            anchor: marked.start,
            head: marked.start,
            ..primary
        });
        let end = marked.start + len_chars(&text);
        self.transact_now(
            vec![Change::insert(marked.start, text)],
            EditKind::Typing,
            |_, before| {
                let mut after = before.clone();
                after.map(|selection| selection.moved(end, false));
                after
            },
        );
        true
    }

    /// Drops the preedit, as an IME cancelling its composition.
    pub fn cancel_marked(&mut self) {
        if let Some(marked) = self.marked.take() {
            self.apply(&[Change::delete(marked.clone())], false);
            let primary = *self.selections.primary();
            self.set_selections(Selections::single(primary.moved(marked.start, false)));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn doc(text: &str) -> Document {
        Document::new(text, None, Indent::default())
    }

    fn type_at_cursors(doc: &mut Document, text: &str) {
        let changes = doc
            .selections()
            .iter()
            .map(|selection| Change {
                range: selection.range(),
                text: text.into(),
            })
            .collect();
        doc.transact(changes, EditKind::Typing, |changes, before| {
            let mut after = before.clone();
            after.map(|selection| {
                let head = edit::map(changes, selection.end(), Bias::After);
                selection.moved(head, false)
            });
            after
        });
    }

    fn text(doc: &Document) -> String {
        doc.rope().to_string()
    }

    /// What a server that had `original` holds after the changes `doc` logged.
    fn server_text(original: &str, doc: &mut Document) -> String {
        let mut replay = Rope::from(original);
        for change in doc.take_lsp_changes() {
            let start = offset_of(&replay, change.start);
            let end = offset_of(&replay, change.end);
            replay.remove(start..end);
            replay.insert(start, &change.text);
        }
        replay.to_string()
    }

    fn json(text: &str) -> Document {
        let json = crate::language::for_path(std::path::Path::new("a.json"));
        Document::new(text, json, Indent::default())
    }

    /// A one-line JSON array of `items` objects, minified.
    fn minified(items: usize) -> String {
        let mut text = String::from("[");
        for index in 0..items {
            let _ = write!(text, "{{\"id\":{index},\"name\":\"item{index}\"}},");
        }
        text.push_str("1]\n");
        text
    }

    #[test]
    fn highlights_should_cover_only_visible_columns() {
        // About 19k chars: long, but under the limit, so syntax stays on.
        let text = minified(700);
        let mut doc = json(&text);
        let whole = doc.highlights(0..1);
        let mut check = |cols: Range<usize>| {
            let spans = doc.highlights_in(0..1, cols.clone(), 4);
            let window = cols.start.saturating_sub(HIGHLIGHT_MARGIN)..cols.end + HIGHLIGHT_MARGIN;
            // Every span within the window, and just what the whole line has there.
            let expected: Vec<_> = whole
                .iter()
                .filter(|(range, _)| range.end > window.start && range.start < window.end)
                .map(|(range, kind)| {
                    (
                        range.start.max(window.start)..range.end.min(window.end),
                        *kind,
                    )
                })
                .collect();
            assert!(
                spans
                    .iter()
                    .all(|(range, _)| window.start <= range.start && range.end <= window.end)
            );
            assert_eq!(spans.to_vec(), expected, "{cols:?}");
            spans.len()
        };
        let (left, middle) = (check(0..100), check(10_000..10_100));
        // The whole line has thousands of spans; a view of it, a few hundred at most.
        assert!(
            whole.len() > 2_000 && left < 300 && middle < 300,
            "{} {left} {middle}",
            whole.len()
        );
    }

    #[test]
    fn a_line_over_the_limit_should_turn_syntax_off_until_it_is_gone() {
        let short = minified(10);
        let long = minified(1_000); // about 27k chars
        let mut doc = json(&short);
        assert!(doc.syntax().is_some() && !doc.has_long_lines());
        // Pasting the long line in turns syntax off, and undoing it brings it back.
        doc.set_selections(Selections::single(Selection::cursor(
            doc.rope().len_chars(),
        )));
        type_at_cursors(&mut doc, &long);
        assert!(doc.syntax().is_none() && doc.has_long_lines());
        assert!(doc.highlights_in(0..2, 0..100, 4).is_empty());
        doc.undo();
        assert!(doc.syntax().is_some() && !doc.has_long_lines());
        assert!(!doc.highlights_in(0..1, 0..100, 4).is_empty());
        // Opening one never parses it.
        let opened = json(&long);
        assert!(opened.syntax().is_none() && opened.has_long_lines());
    }

    #[test]
    fn has_long_line_should_find_one_line_among_many() {
        let mut text = "short line\n".repeat(5_000);
        assert!(!has_long_line(&Rope::from(text.as_str())));
        text.insert_str(30_000, &"x".repeat(LONG_LINE));
        assert!(has_long_line(&Rope::from(text.as_str())));
        // Exactly at the limit is still fine.
        assert!(!has_long_line(&Rope::from("x".repeat(LONG_LINE).as_str())));
    }

    #[test]
    fn cached_highlights_should_not_requery() {
        let mut doc = json("{\"a\": 1}\n{\"b\": 2}\n");
        let first = doc.highlights_in(0..2, 0..80, 4);
        // A blink or a cursor move repaints with the same view and text: no query.
        doc.set_selections(Selections::single(Selection::cursor(3)));
        let again = doc.highlights_in(0..2, 0..80, 4);
        assert_eq!((doc.highlight_queries, &*first), (1, &*again));
        // Scrolling, or an edit, runs it again.
        doc.highlights_in(0..1, 0..80, 4);
        assert_eq!(doc.highlight_queries, 2);
        type_at_cursors(&mut doc, " ");
        doc.highlights_in(0..1, 0..80, 4);
        assert_eq!(doc.highlight_queries, 3);
    }

    #[test]
    fn many_cursor_edits_should_parse_to_the_same_tree_as_a_fresh_parse() {
        // Editing the tree per change and reparsing once stays right however many cursors:
        // a full reparse instead measured slower at every count tried (100 to 5000).
        let rust = crate::language::for_path(std::path::Path::new("a.rs"));
        let source = "fn f() { let x = 1; }\n".repeat(200);
        for cursors in [1, 64, 200] {
            let mut doc = Document::new(&source, rust, Indent::default());
            let selections = (0..cursors)
                .map(|line| Selection::cursor(doc.rope().line_to_char(line) + 17))
                .collect();
            doc.set_selections(Selections::from_vec(selections, 0));
            type_at_cursors(&mut doc, "\"s");
            let mut fresh = Document::new(&text(&doc), rust, Indent::default());
            let tree = |doc: &Document| {
                doc.syntax()
                    .map(|syntax| syntax.tree().root_node().to_sexp())
            };
            assert_eq!(tree(&doc), tree(&fresh), "{cursors} cursors");
            let lines = doc.rope().len_lines();
            assert_eq!(doc.highlights(0..lines), fresh.highlights(0..lines));
        }
    }

    #[test]
    fn crlf_and_bom_should_survive_a_round_trip() {
        let doc = doc("\u{feff}a\r\nb\r\n");
        assert_eq!(
            (text(&doc), doc.text_for_save()),
            ("a\nb\n".to_owned(), "\u{feff}a\r\nb\r\n".to_owned())
        );
    }

    #[test]
    fn typing_should_insert_at_every_cursor() {
        let mut doc = doc("ab\ncd\n");
        doc.set_selections(Selections::from_vec(
            vec![Selection::cursor(1), Selection::cursor(4)],
            1,
        ));
        type_at_cursors(&mut doc, "X");
        assert_eq!(
            (
                text(&doc),
                doc.selections().iter().map(|s| s.head).collect::<Vec<_>>()
            ),
            ("aXb\ncXd\n".to_owned(), vec![2, 6])
        );
    }

    #[test]
    fn typing_should_undo_as_one_step_and_redo() {
        let mut doc = doc("");
        for ch in ["a", "b", "c"] {
            type_at_cursors(&mut doc, ch);
        }
        doc.undo();
        let undone = text(&doc);
        doc.redo();
        assert_eq!((undone, text(&doc)), (String::new(), "abc".to_owned()));
    }

    #[test]
    fn moving_the_cursor_should_end_an_undo_step() {
        let mut doc = doc("");
        type_at_cursors(&mut doc, "a");
        doc.set_selections(Selections::single(Selection::cursor(0)));
        type_at_cursors(&mut doc, "b");
        doc.undo();
        assert_eq!(text(&doc), "a");
    }

    #[test]
    fn undoing_back_to_the_saved_text_should_make_it_clean() {
        let mut doc = doc("x");
        type_at_cursors(&mut doc, "a");
        let dirty = doc.is_dirty();
        doc.undo();
        assert_eq!((dirty, doc.is_dirty()), (true, false));
    }

    #[test]
    fn typing_after_a_save_should_not_join_the_step_before_it() {
        let mut doc = doc("");
        type_at_cursors(&mut doc, "a");
        doc.mark_saved();
        type_at_cursors(&mut doc, "b");
        doc.undo();
        assert_eq!((text(&doc), doc.is_dirty()), ("a".to_owned(), false));
    }

    #[test]
    fn the_lsp_log_should_apply_in_order_to_the_old_text() {
        let mut doc = doc("ab\ncd\n");
        doc.set_selections(Selections::from_vec(
            vec![Selection::cursor(1), Selection::cursor(4)],
            1,
        ));
        type_at_cursors(&mut doc, "中");
        assert_eq!(server_text("ab\ncd\n", &mut doc), text(&doc));
    }

    #[test]
    fn utf16_positions_should_count_surrogate_pairs() {
        let rope = Rope::from("a😀b\nc");
        assert_eq!(
            (
                position_of(&rope, 2),
                offset_of(
                    &rope,
                    Position {
                        line: 0,
                        character: 3
                    }
                ),
                offset_of(
                    &rope,
                    Position {
                        line: 0,
                        character: 99
                    }
                ),
                offset_of(
                    &rope,
                    Position {
                        line: 9,
                        character: 0
                    }
                )
            ),
            (
                Position {
                    line: 0,
                    character: 3
                },
                2,
                3,
                5
            )
        );
    }

    #[test]
    fn set_diagnostics_should_clamp_ranges_into_the_text() {
        let mut doc = doc("ab");
        doc.set_diagnostics(vec![
            Diagnostic {
                range: 5..9,
                severity: Severity::Error,
                message: "past end".into(),
                source: None,
            },
            Diagnostic {
                range: 1..99,
                severity: Severity::Warning,
                message: "clipped".into(),
                source: None,
            },
        ]);
        assert_eq!(
            doc.diagnostics()
                .iter()
                .map(|diagnostic| diagnostic.range.clone())
                .collect::<Vec<_>>(),
            vec![1..2, 2..2]
        );
    }

    #[test]
    fn diagnostics_should_move_with_the_text() {
        let mut doc = doc("let x = y;\n");
        doc.set_diagnostics(vec![Diagnostic {
            range: 8..9,
            severity: Severity::Error,
            message: "unknown y".into(),
            source: None,
        }]);
        doc.set_selections(Selections::single(Selection::cursor(0)));
        type_at_cursors(&mut doc, "// ");
        assert_eq!(doc.diagnostics()[0].range, 11..12);
    }

    #[test]
    fn a_preedit_should_reach_undo_and_the_server_only_when_committed() {
        let mut doc = doc("x");
        doc.set_selections(Selections::single(Selection::cursor(1)));
        doc.set_marked(None, "zh", None);
        doc.set_marked(None, "zhong", None);
        let composing = (text(&doc), doc.take_lsp_changes().len());
        doc.set_marked(None, "中", None);
        doc.commit_marked();
        let log = doc.take_lsp_changes();
        doc.undo();
        assert_eq!(
            (composing, log.len(), text(&doc)),
            (("xzhong".to_owned(), 0), 1, "x".to_owned())
        );
    }

    #[test]
    fn composing_over_a_selection_should_delete_it_undoably_and_tell_the_server() {
        let mut doc = doc("hello world");
        doc.set_selections(Selections::single(Selection::new(0, 5)));
        doc.set_marked(None, "n", None);
        let composing = (text(&doc), doc.text_for_server().to_string());
        doc.set_marked(None, "你", None);
        doc.commit_marked();
        let committed = (text(&doc), server_text("hello world", &mut doc));
        doc.undo();
        assert_eq!(
            (composing, committed, text(&doc), doc.is_dirty()),
            (
                ("n world".to_owned(), " world".to_owned()),
                ("你 world".to_owned(), "你 world".to_owned()),
                "hello world".to_owned(),
                false
            )
        );
    }

    #[test]
    fn a_composition_cancelled_over_a_selection_then_typed_should_undo_to_the_selection() {
        let mut doc = doc("abcdef");
        doc.set_selections(Selections::single(Selection::cursor(6)));
        type_at_cursors(&mut doc, "X");
        doc.set_selections(Selections::single(Selection::new(0, 6)));
        doc.set_marked(None, "y", None);
        doc.cancel_marked();
        type_at_cursors(&mut doc, "Y");
        let typed = (text(&doc), server_text("abcdef", &mut doc));
        doc.undo();
        let undone = text(&doc);
        doc.undo();
        assert_eq!(
            (typed, undone, text(&doc)),
            (
                ("YX".to_owned(), "YX".to_owned()),
                "abcdefX".to_owned(),
                "abcdef".to_owned()
            )
        );
    }

    #[test]
    fn a_new_preedit_over_part_of_the_old_should_keep_the_server_in_step() {
        let mut doc = doc("abc ");
        doc.set_selections(Selections::single(Selection::cursor(4)));
        doc.set_marked(None, "zhong", None);
        doc.set_marked(Some(7..9), "X", None);
        doc.set_marked(Some(2..5), "Y", None);
        doc.commit_marked();
        assert_eq!(server_text("abc ", &mut doc), text(&doc));
    }

    #[test]
    fn reload_should_replace_the_text_undoably_and_mark_it_saved() {
        let mut doc = doc("old\n");
        doc.reload("new\r\n");
        let reloaded = (text(&doc), doc.is_dirty(), doc.line_ending());
        doc.undo();
        assert_eq!(
            (reloaded, text(&doc)),
            (
                ("new\n".to_owned(), false, LineEnding::Crlf),
                "old\n".to_owned()
            )
        );
    }

    #[test]
    fn reload_should_save_with_the_bom_the_file_has_now() {
        let mut gained = doc("a\n");
        gained.reload("\u{feff}b\n");
        let mut lost = doc("\u{feff}a\n");
        lost.reload("b\n");
        assert_eq!(
            (gained.text_for_save(), lost.text_for_save()),
            ("\u{feff}b\n".to_owned(), "b\n".to_owned())
        );
    }

    #[test]
    fn apply_edits_with_crlf_should_save_single_crlf() {
        let mut doc = doc("x\r\ny\r\n");
        doc.set_selections(Selections::single(Selection::cursor(0)));
        type_at_cursors(&mut doc, "a\r\nb\rc");
        assert_eq!(
            (text(&doc), doc.text_for_save()),
            (
                "a\nb\ncx\ny\n".to_owned(),
                "a\r\nb\r\ncx\r\ny\r\n".to_owned()
            )
        );
    }

    #[test]
    fn from_server_should_skip_the_preedit() {
        let mut doc = doc("ab\ncd");
        doc.set_selections(Selections::single(Selection::cursor(1)));
        doc.set_marked(None, "zh", None);
        let at = |line, character| Position { line, character };
        assert_eq!(
            (
                text(&doc),
                doc.from_server(at(0, 1)),
                doc.from_server(at(0, 2)),
                doc.from_server(at(1, 1)),
                doc.to_server(2),
                doc.to_server(4),
                doc.to_server(6),
            ),
            ("azhb\ncd".to_owned(), 1, 4, 6, at(0, 1), at(0, 2), at(1, 1))
        );
    }

    #[test]
    fn is_current_should_be_false_while_composing() {
        let mut doc = doc("ab");
        doc.set_selections(Selections::single(Selection::cursor(1)));
        let revision = doc.revision();
        let before = doc.is_current(revision);
        doc.set_marked(None, "zh", None);
        let composing = doc.is_current(revision);
        doc.commit_marked();
        assert_eq!(
            (
                before,
                composing,
                doc.is_current(revision),
                doc.is_current(doc.revision())
            ),
            (true, false, false, true)
        );
    }

    #[test]
    fn typing_should_undo_one_word_at_a_time() {
        let mut doc = doc("");
        for ch in "foo bar".chars() {
            type_at_cursors(&mut doc, &ch.to_string());
        }
        doc.undo();
        let once = text(&doc);
        doc.undo();
        assert_eq!((once, text(&doc)), ("foo ".to_owned(), String::new()));
    }

    #[test]
    fn undo_should_drop_the_oldest_steps_past_the_cap() {
        let mut doc = doc("");
        for ch in ["a", "b", "c"] {
            doc.transact(
                vec![Change::insert(doc.rope().len_chars(), ch)],
                EditKind::Other,
                |_, before| before.clone(),
            );
        }
        doc.trim_undo(2, usize::MAX);
        let kept = (doc.undo(), doc.undo(), doc.undo());
        assert_eq!((kept, text(&doc)), ((true, true, false), "a".to_owned()));
    }

    #[test]
    fn undo_should_drop_the_oldest_steps_past_the_size_cap_but_keep_the_newest() {
        let mut doc = doc("");
        for chunk in ["aaaa", "bbbb"] {
            doc.transact(
                vec![Change::insert(doc.rope().len_chars(), chunk)],
                EditKind::Other,
                |_, before| before.clone(),
            );
        }
        doc.trim_undo(usize::MAX, 1);
        let kept = (doc.undo(), doc.undo());
        assert_eq!(
            (kept, text(&doc), doc.undo_bytes),
            ((true, false), "aaaa".to_owned(), 0)
        );
    }

    #[test]
    fn dropping_the_saved_state_from_undo_should_leave_the_doc_dirty() {
        let mut doc = doc("x");
        type_at_cursors(&mut doc, "a");
        doc.set_selections(Selections::single(Selection::cursor(0)));
        type_at_cursors(&mut doc, "b");
        doc.trim_undo(1, usize::MAX);
        while doc.undo() {}
        assert!(doc.is_dirty());
    }

    #[test]
    fn reload_should_store_minimal_diff() {
        let mut doc = doc("one\ntwo\nthree\n");
        doc.reload("one\n2\nthree\n");
        let entry = doc.undo.back().map(|entry| &entry.steps[0].forward);
        assert_eq!(
            entry,
            Some(&vec![Change {
                range: 4..7,
                text: "2".into()
            }])
        );
    }

    #[test]
    fn reload_diff_should_handle_repeats_and_shrinking() {
        for (old, new) in [
            ("aaa", "aa"),
            ("aa", "aaa"),
            ("abc", ""),
            ("", "abc"),
            ("ab中", "a中"),
        ] {
            let mut doc = doc(old);
            doc.reload(new);
            let reloaded = text(&doc);
            doc.undo();
            assert_eq!((reloaded.as_str(), text(&doc).as_str()), (new, old));
        }
    }

    #[test]
    fn undo_reload_should_restore_line_ending() {
        let mut doc = doc("old\n");
        doc.reload("\u{feff}new\r\n");
        doc.undo();
        let undone = (doc.line_ending(), doc.text_for_save());
        doc.redo();
        assert_eq!(
            (undone, doc.line_ending(), doc.text_for_save()),
            (
                (LineEnding::Lf, "old\n".to_owned()),
                LineEnding::Crlf,
                "\u{feff}new\r\n".to_owned()
            )
        );
    }

    #[test]
    fn a_lone_cr_before_a_line_break_should_join_it_not_add_one() {
        let mut doc = doc("a\r\nb\r\n");
        // A formatter's minimal edit turning `\n` into `\r\n`: a `\r` before the break.
        doc.transact(
            vec![Change::insert(1, "\r")],
            EditKind::Other,
            |_, before| before.clone(),
        );
        let alone = doc.text_for_save();
        // The `\n` it joins may come from the next change instead.
        doc.transact(
            vec![
                Change {
                    range: 0..1,
                    text: "z\r".into(),
                },
                Change {
                    range: 1..2,
                    text: "\nq".into(),
                },
            ],
            EditKind::Other,
            |_, before| before.clone(),
        );
        assert_eq!(
            (alone, doc.text_for_save()),
            ("a\r\nb\r\n".to_owned(), "z\r\nqb\r\n".to_owned())
        );
    }

    #[test]
    fn a_lone_cr_elsewhere_should_still_be_a_line_break() {
        let mut doc = doc("ab");
        doc.transact(
            vec![Change::insert(1, "\r")],
            EditKind::Other,
            |_, before| before.clone(),
        );
        assert_eq!(text(&doc), "a\nb");
    }

    #[test]
    fn undo_size_should_count_the_selections_kept() {
        let mut doc = doc(&"x\n".repeat(1000));
        let cursors = (0..1000).map(|line| Selection::cursor(line * 2)).collect();
        doc.set_selections(Selections::from_vec(cursors, 1000));
        type_at_cursors(&mut doc, "a");
        let one = doc.undo_bytes;
        type_at_cursors(&mut doc, "b");
        let selection = std::mem::size_of::<Selection>();
        assert_eq!(
            (one >= 2 * 1000 * selection, doc.undo_bytes - one),
            (true, 1000)
        );
    }

    #[test]
    fn undoing_a_reload_should_bring_back_the_mixed_endings_flag() {
        let mut doc = doc("a\r\nb\n");
        doc.reload("c\nd\n");
        let reloaded = doc.had_mixed_endings();
        doc.undo();
        let undone = doc.had_mixed_endings();
        doc.redo();
        assert_eq!(
            (reloaded, undone, doc.had_mixed_endings()),
            (false, true, false)
        );
    }

    #[test]
    fn set_marked_should_count_the_selected_range_in_the_text_that_goes_in() {
        let mut doc = doc("");
        doc.set_marked(None, "a\r\nb", Some(3..4));
        let primary = *doc.selections().primary();
        assert_eq!(
            (text(&doc), primary.anchor, primary.head),
            ("a\nb".to_owned(), 2, 3)
        );
    }

    #[test]
    fn had_mixed_endings_should_follow_the_file() {
        let mut doc = doc("a\r\nb\nc");
        let opened = doc.had_mixed_endings();
        doc.reload("a\nb\n");
        assert_eq!((opened, doc.had_mixed_endings()), (true, false));
    }

    /// Replaces `range` with `text` as one edit, leaving the cursor where it was.
    fn edit_at(doc: &mut Document, range: Range<usize>, text: &str) {
        doc.transact(
            vec![Change {
                range,
                text: text.into(),
            }],
            EditKind::Other,
            |_, before| before.clone(),
        );
    }

    #[test]
    fn anchors_should_follow_the_text_through_edits_and_undo() {
        let mut doc = doc("one two three\n");
        let two = doc.anchor(4);
        let three = doc.anchor(8);
        // Text in front shifts both; text inserted right at one goes before it.
        edit_at(&mut doc, 0..0, ">> ");
        edit_at(&mut doc, 7..7, "2=");
        assert_eq!((doc.resolve(two), doc.resolve(three)), (Some(9), Some(13)));
        // Deleting the text around one leaves it where the text was.
        edit_at(&mut doc, 8..14, "");
        assert_eq!((doc.resolve(two), doc.resolve(three)), (Some(8), Some(8)));
        // Undo puts the text back in front of them: they follow the text after them.
        doc.undo();
        assert_eq!(doc.resolve(two), Some(14));
        doc.release(two);
        assert_eq!((doc.resolve(two), doc.resolve(three)), (None, Some(14)));
    }

    #[test]
    fn anchors_past_the_cap_should_drop_the_oldest() {
        let mut doc = doc("abc");
        let first = doc.anchor(3);
        let second = doc.anchor(0);
        for _ in 2..MAX_ANCHORS {
            doc.anchor(1);
        }
        assert_eq!(doc.resolve(first), Some(3));
        let last = doc.anchor(9);
        assert_eq!(
            (doc.resolve(first), doc.resolve(second), doc.resolve(last)),
            (None, Some(0), Some(3))
        );
        assert_eq!(doc.anchors.len(), MAX_ANCHORS);
    }

    #[test]
    fn auto_pairs_should_move_with_edits_and_go_when_edited_or_left() {
        let mut doc = doc("f()\ng()\n");
        doc.set_selections(Selections::single(Selection::cursor(2)));
        doc.track_auto_closers([2, 6]);
        // The pair no cursor is inside isn't kept.
        assert_eq!(doc.auto_closers(), [2]);
        // Text before the pair moves it, and the cursor with it.
        doc.transact(
            vec![Change {
                range: 0..0,
                text: "x".into(),
            }],
            EditKind::Other,
            |_, _| Selections::single(Selection::cursor(3)),
        );
        assert!(doc.is_auto_closer(3));
        // Typing right before the closer keeps it, past the text.
        edit_at(&mut doc, 3..3, "a");
        assert_eq!(doc.auto_closers(), [4]);
        // Replacing it makes it the user's.
        edit_at(&mut doc, 4..5, ")");
        assert_eq!(doc.auto_closers(), [0usize; 0]);
        // So does replacing the opener.
        doc.set_selections(Selections::single(Selection::cursor(4)));
        doc.track_auto_closers([4]);
        edit_at(&mut doc, 3..4, "[");
        assert_eq!(doc.auto_closers(), [0usize; 0]);
        // The cursor leaving the pair, even onto its opener, forgets it.
        doc.track_auto_closers([4]);
        doc.set_selections(Selections::single(Selection::cursor(3)));
        assert_eq!(doc.auto_closers(), [0usize; 0]);
        // So does any selection that isn't empty, even inside the pair.
        doc.set_selections(Selections::single(Selection::cursor(4)));
        doc.track_auto_closers([4]);
        doc.set_selections(Selections::single(Selection::new(4, 3)));
        assert_eq!(doc.auto_closers(), [0usize; 0]);
    }

    #[test]
    fn auto_pairs_should_survive_an_undo_that_leaves_them_alone() {
        let mut doc = doc("f(a b)");
        doc.set_selections(Selections::single(Selection::cursor(5)));
        doc.track_auto_closers([5]);
        edit_at(&mut doc, 5..5, "c");
        assert_eq!(doc.auto_closers(), [6]);
        doc.undo();
        assert_eq!(doc.auto_closers(), [5]);
        doc.redo();
        assert_eq!(doc.auto_closers(), [6]);
    }
}
