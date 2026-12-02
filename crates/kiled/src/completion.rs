//! What the language server adds to an editor: completion as you type, hover, Go to
//! Definition, Format Document, and stepping through problems (DESIGN.md §6.2).

use std::{ops::Range, rc::Rc, time::Duration};

use gpui::{
    AnyElement, App, Context, Hsla, MouseButton, Pixels, Point, ScrollStrategy, SharedString,
    UniformListScrollHandle, Window, anchored, deferred, div, point, prelude::*, px, uniform_list,
};
use kiled_core::{
    document::{Diagnostic, Document, Position, Severity},
    edit::{Change, len_chars},
    fuzzy,
    lsp::protocol::{self, Capabilities, CompletionItem},
    ops,
    text::{is_word_char, normalize_breaks},
};

use crate::{
    editor::{Editor, EditorEvent},
    editor_element::f,
    theme::Theme,
};

/// Rows the completion menu shows before it scrolls.
const MENU_ROWS: usize = 10;
const MENU_ROW_HEIGHT: Pixels = px(22.);
/// How long the pointer rests on a word before its hover is asked for.
const HOVER_DELAY: Duration = Duration::from_millis(350);
/// Typing pauses this long before a server that waits to be asked is asked for problems.
const PULL_DELAY: Duration = Duration::from_millis(250);
/// How long a server gets to answer what is asked as you type or point (completion, hover,
/// Go to Definition) before it is given up on, so a hung server can't hold the menu shut.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Formatting a large file takes longer.
const FORMAT_TIMEOUT: Duration = Duration::from_secs(30);
/// Checking a whole file for problems may take as long; a newer pull replaces it anyway.
const PULL_TIMEOUT: Duration = Duration::from_secs(30);
/// The most items the completion menu lists: past that, typing narrows them.
const MENU_LIMIT: usize = 200;

/// An open completion menu.
pub struct CompletionMenu {
    items: Vec<CompletionItem>,
    /// The items that match what is typed, best first, ready to draw: shared with the list
    /// so a frame clones none of them.
    shown: Rc<[Row]>,
    selected: usize,
    /// Where the word being completed starts.
    start: usize,
    /// Where the cursor was when the server was asked, in its terms: its edits' ranges are
    /// placed in the text as it was then.
    asked_at: Position,
    /// Typing more asks the server again instead of narrowing these.
    incomplete: bool,
    scroll: UniformListScrollHandle,
}

/// One item as the menu lists it.
struct Row {
    /// Into `items`.
    index: usize,
    label: SharedString,
    /// The label's chars that match what is typed.
    positions: Vec<usize>,
    detail: SharedString,
    kind: &'static str,
}

/// What a completion request was asked for: its reply is for this word only.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Asked {
    /// Where the word being completed started.
    start: usize,
    /// The cursor, in the server's terms.
    at: Position,
}

/// A hover popover, over the word it is about.
pub struct Hover {
    range: Range<usize>,
    text: SharedString,
}

/// LSP's completion kinds, as a short label beside the item.
fn kind_label(kind: Option<u64>) -> &'static str {
    match kind {
        Some(2..=4) => "fn",
        Some(5 | 10) => "field",
        Some(6) => "var",
        Some(7 | 22) => "type",
        Some(8) => "trait",
        Some(9) => "mod",
        Some(12) => "value",
        Some(13 | 20) => "enum",
        Some(14) => "kw",
        Some(21) => "const",
        _ => "",
    }
}

impl Editor {
    /// The word being typed: where it starts, and the text from there to the cursor.
    fn typed_word(&self) -> (usize, String) {
        let rope = self.doc.rope();
        let head = self.doc.selections().primary().head;
        let mut start = head;
        while start > 0 && is_word_char(rope.char(start - 1)) {
            start -= 1;
        }
        (start, rope.slice(start..head).to_string())
    }

    /// After typing `text`: opens completion on a trigger char or the start of a word.
    pub(crate) fn typed(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(server) = self.server else {
            return;
        };
        let Some(caps) = self.lsp.read(cx).capabilities(server) else {
            return;
        };
        if !caps.completion {
            return;
        }
        let mut chars = text.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return;
        };
        let trigger = caps
            .completion_triggers
            .iter()
            .any(|trigger| trigger.ends_with(ch));
        if trigger {
            self.request_completion(Some(ch), cx);
        } else if is_word_char(ch) && self.completion.is_none() && self.completion_task.is_none() {
            self.request_completion(None, cx);
        }
    }

    fn request_completion(&mut self, trigger: Option<char>, cx: &mut Context<Self>) {
        let (Some(server), Some(uri)) = (self.server, self.uri()) else {
            return;
        };
        let head = self.doc.selections().primary().head;
        let asked = Asked {
            start: self.typed_word().0,
            at: self.doc.to_server(head),
        };
        let Some(request) = self.lsp.read(cx).request_with(
            server,
            "textDocument/completion",
            protocol::completion_params(&uri, asked.at, trigger),
            REQUEST_TIMEOUT,
        ) else {
            return;
        };
        // Replacing an earlier request's task drops its future, which cancels it.
        self.completion_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.completion_task = None;
                // A failure is not shown: completion is asked for as you type, and a server
                // that gave up because the text moved on (`is_stale`) is asked again anyway.
                let Ok(result) = result else {
                    return;
                };
                let (items, incomplete) = protocol::completion(&result);
                this.completion_arrived(asked, items, incomplete, cx);
            });
        }));
    }

    /// A completion reply: it opens the menu only if the cursor is still in the word it was
    /// asked for. A reply late enough that a space (or a click) has started another word is
    /// for a word that is gone, and Enter would otherwise replace what was typed since.
    pub(crate) fn completion_arrived(
        &mut self,
        asked: Asked,
        items: Vec<CompletionItem>,
        incomplete: bool,
        cx: &mut Context<Self>,
    ) {
        let (start, _) = self.typed_word();
        let head = self.doc.selections().primary().head;
        if self.doc.selections().len() > 1 || start != asked.start || head < asked.start {
            return;
        }
        self.completion = Some(CompletionMenu {
            items,
            shown: Rc::new([]),
            selected: 0,
            start,
            asked_at: asked.at,
            incomplete,
            scroll: UniformListScrollHandle::new(),
        });
        // What was typed while the server thought narrows the list here.
        self.filter_completion(cx);
    }

    /// Narrows the menu to what matches the word typed so far; closes it when nothing does.
    fn filter_completion(&mut self, cx: &mut Context<Self>) {
        let (start, typed) = self.typed_word();
        let Some(menu) = &mut self.completion else {
            return;
        };
        menu.start = start;
        menu.shown = shown_rows(&menu.items, &typed);
        menu.selected = 0;
        if menu.shown.is_empty() {
            self.completion = None;
        }
        cx.notify();
    }

    /// After an edit: the menu follows the word being typed, or closes when it is left.
    pub(crate) fn refresh_completion(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = &self.completion else {
            // A request still out for a word that was left (a space typed) is dropped, and
            // with it the server's work, so a new word can ask afresh.
            if self.completion_task.is_some() && self.left_word(cx) {
                self.completion_task = None;
            }
            return;
        };
        let (start, _) = self.typed_word();
        let head = self.doc.selections().primary().head;
        // The menu belongs to the word it opened in; typing past its end closes it.
        let left = self.doc.selections().len() > 1 || head < menu.start || start != menu.start;
        if left {
            self.close_completion();
        } else if menu.incomplete {
            self.request_completion(None, cx);
        } else {
            self.filter_completion(cx);
        }
    }

    /// Whether the cursor is outside any word completion could be asked for: not right
    /// after a word char or a trigger char, or there are several cursors.
    fn left_word(&self, cx: &App) -> bool {
        if self.doc.selections().len() > 1 {
            return true;
        }
        if !self.typed_word().1.is_empty() {
            return false;
        }
        let head = self.doc.selections().primary().head;
        let Some(before) = head.checked_sub(1).map(|at| self.doc.rope().char(at)) else {
            return true;
        };
        let after_trigger = self.capabilities(cx).is_some_and(|caps| {
            caps.completion_triggers
                .iter()
                .any(|trigger| trigger.ends_with(before))
        });
        !after_trigger
    }

    /// What this editor's server can do, once it runs.
    fn capabilities<'a>(&self, cx: &'a App) -> Option<&'a Capabilities> {
        self.lsp.read(cx).capabilities(self.server?)
    }

    pub(crate) fn close_completion(&mut self) {
        self.completion = None;
        self.completion_task = None;
    }

    pub(crate) fn trigger_suggest(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.server.is_none() || self.uri().is_none() {
            self.message = Some("No language server for this file".into());
            cx.notify();
            return;
        }
        self.request_completion(None, cx);
    }

    fn step_completion(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.completion {
            let count = menu.shown.len().cast_signed();
            let selected = menu.selected.cast_signed() + by;
            menu.selected = if by.abs() > 1 {
                selected.clamp(0, count - 1)
            } else {
                selected.rem_euclid(count)
            }
            .unsigned_abs();
            let strategy = if by > 0 {
                ScrollStrategy::Bottom
            } else {
                ScrollStrategy::Top
            };
            menu.scroll.scroll_to_item(menu.selected, strategy);
            cx.notify();
        }
    }

    pub(crate) fn completion_next(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_completion(1, cx);
    }

    pub(crate) fn completion_previous(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_completion(-1, cx);
    }

    pub(crate) fn completion_next_page(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_completion(MENU_ROWS.cast_signed(), cx);
    }

    pub(crate) fn completion_previous_page(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_completion(-MENU_ROWS.cast_signed(), cx);
    }

    pub(crate) fn completion_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.close_completion();
        cx.notify();
    }

    /// Enter or Tab: the selected item replaces the word typed, and its extra edits (an
    /// import) go in too, asked for from the server if it hadn't sent them.
    pub(crate) fn completion_accept(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.completion.take() else {
            return;
        };
        self.completion_task = None;
        let Some(item) = menu
            .shown
            .get(menu.selected)
            .and_then(|row| menu.items.get(row.index))
            .cloned()
        else {
            return;
        };
        // The server knows no preedit; with it typed, the text is what it can place edits in.
        self.commit_marked(cx);
        let head = self.doc.selections().primary().head;
        let (start, replaced_end) = match &item.edit {
            Some(edit) => (
                self.doc.from_server(edit.start).min(head),
                edit_end(&self.doc, edit.end, menu.asked_at, head),
            ),
            None => (menu.start.min(head), head),
        };
        // The extras come first: they end at or before `start`, so the whole set stays
        // sorted as `apply_edits` needs it, and the main edit lands last.
        let mut changes = extra_edits(&self.doc, &item.additional, start);
        let shift: isize = changes.iter().map(Change::delta).sum();
        // Measured as the document will hold it: a `\r` it gets becomes a plain break.
        let text = normalize_breaks(&item.insert_text);
        let end = start + len_chars(&text);
        changes.push(Change {
            range: start..replaced_end,
            text,
        });
        self.edit(cx, |doc| {
            let accepted = ops::apply_edits(doc, changes);
            if accepted {
                let cursor = end.saturating_add_signed(shift);
                ops::select_range(doc, cursor..cursor);
            }
            accepted
        });
        let resolve = item.additional.is_empty()
            && self.server.is_some_and(|server| {
                self.lsp
                    .read(cx)
                    .capabilities(server)
                    .is_some_and(|caps| caps.completion_resolve)
            });
        if resolve {
            self.resolve_completion(item.raw, start, cx);
        }
    }

    /// Asks the server for an accepted item's extra edits, and makes them if nothing was
    /// typed since and they stay clear of the inserted text.
    fn resolve_completion(
        &mut self,
        item: serde_json::Value,
        start: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self.server else {
            return;
        };
        let Some(request) =
            self.lsp
                .read(cx)
                .request_with(server, "completionItem/resolve", item, REQUEST_TIMEOUT)
        else {
            return;
        };
        let revision = self.doc.revision();
        cx.spawn(async move |this, cx| {
            let Ok(resolved) = request.await else {
                return;
            };
            let edits = protocol::text_edits(&resolved["additionalTextEdits"]);
            if edits.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if !this.doc.is_current(revision) {
                    return;
                }
                let changes = extra_edits(&this.doc, &edits, start);
                this.edit(cx, |doc| ops::apply_edits(doc, changes));
            });
        })
        .detach();
    }

    // ── diagnostics a server waits to be asked for ────────────────────────────────────

    /// Asks a server that doesn't push its diagnostics for them, once typing pauses. A
    /// result for a text that has changed since is dropped; the next pause asks again.
    pub(crate) fn pull_diagnostics(&mut self, cx: &mut Context<Self>) {
        let (Some(server), Some(uri)) = (self.server, self.uri()) else {
            return;
        };
        let pulls = self
            .lsp
            .read(cx)
            .capabilities(server)
            .is_some_and(|caps| caps.pull_diagnostics);
        if !pulls {
            return;
        }
        let lsp = self.lsp.clone();
        self.pull_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PULL_DELAY).await;
            let Ok((request, revision)) = this.update(cx, |this, cx| {
                let request = lsp.read(cx).request_with(
                    server,
                    "textDocument/diagnostic",
                    protocol::document(&uri),
                    PULL_TIMEOUT,
                );
                (request, this.doc.revision())
            }) else {
                return;
            };
            let Some(request) = request else {
                return;
            };
            let Ok(result) = request.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if !pulled_still_fit(&this.doc, revision) {
                    return;
                }
                if let Some(list) = protocol::pulled_diagnostics(&result) {
                    this.set_diagnostics(list, None, cx);
                }
            });
        }));
    }

    // ── hover ─────────────────────────────────────────────────────────────────────────

    /// The pointer moved over the text: after a rest, the hover for the word under it.
    pub(crate) fn hover_at(
        &mut self,
        position: Point<Pixels>,
        _: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(geometry) = self.geometry else {
            return;
        };
        if !geometry.bounds.contains(&position) || position.x < geometry.text_left {
            if self.hover.take().is_some() {
                cx.notify();
            }
            self.hover_task = None;
            return;
        }
        let Some(offset) = self.offset_at(position) else {
            return;
        };
        if self
            .hover
            .as_ref()
            .is_some_and(|hover| hover.range.contains(&offset))
        {
            return;
        }
        if self.hover.take().is_some() {
            cx.notify();
        }
        self.hover_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_DELAY).await;
            let _ = this.update(cx, |this, cx| this.request_hover(offset, false, cx));
        }));
    }

    pub(crate) fn show_hover(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let head = self.doc.selections().primary().head;
        self.request_hover(head, true, cx);
    }

    /// Shows what the server says about `offset`, with the problems there. `asked`: the user
    /// asked from the keyboard, so a server that can't hover is said to be one.
    fn request_hover(&mut self, offset: usize, asked: bool, cx: &mut Context<Self>) {
        let word = kiled_core::movement::word_at(self.doc.rope(), offset);
        let problems: Vec<String> = self
            .doc
            .diagnostics()
            .iter()
            .filter(|diagnostic| {
                diagnostic.range.start <= offset
                    && offset <= diagnostic.range.end.max(diagnostic.range.start + 1)
            })
            .map(problem_text)
            .collect();
        let range = if word.is_empty() {
            offset..offset + 1
        } else {
            word
        };
        let hovers = self.capabilities(cx).map(|caps| caps.hover);
        let request = match (self.server, self.uri(), hovers) {
            (Some(server), Some(uri), Some(true)) => self.lsp.read(cx).request_with(
                server,
                "textDocument/hover",
                protocol::document_position(&uri, self.doc.to_server(offset)),
                REQUEST_TIMEOUT,
            ),
            _ => None,
        };
        // Only worth saying when nothing else will show.
        let unavailable = (asked && problems.is_empty())
            .then(|| unavailable("Hover", self.server.is_some(), hovers))
            .flatten();
        let revision = self.doc.revision();
        self.hover_task = Some(cx.spawn(async move |this, cx| {
            let info = match request {
                Some(request) => request
                    .await
                    .ok()
                    .and_then(|result| protocol::hover(&result)),
                None => None,
            };
            let _ = this.update(cx, |this, cx| {
                this.hover_task = None;
                if !this.doc.is_current(revision) {
                    return;
                }
                let text: Vec<String> = problems.into_iter().chain(info).collect();
                if text.is_empty() {
                    if let Some(unavailable) = unavailable {
                        this.message = Some(unavailable);
                        cx.notify();
                    }
                    return;
                }
                this.hover = Some(Hover {
                    range,
                    text: text.join("\n\n").into(),
                });
                cx.notify();
            });
        }));
    }

    // ── definition, formatting, problems ──────────────────────────────────────────────

    pub(crate) fn go_to_definition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let head = self.doc.selections().primary().head;
        self.go_to_definition_at(head, window, cx);
    }

    pub(crate) fn go_to_definition_at(
        &mut self,
        offset: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(server), Some(uri)) = (self.server, self.uri()) else {
            self.message = Some("No language server for this file".into());
            cx.notify();
            return;
        };
        let defines = self.capabilities(cx).map(|caps| caps.definition);
        if let Some(unavailable) = unavailable("Go to Definition", true, defines) {
            self.message = Some(unavailable);
            cx.notify();
            return;
        }
        let Some(request) = self.lsp.read(cx).request_with(
            server,
            "textDocument/definition",
            protocol::document_position(&uri, self.doc.to_server(offset)),
            REQUEST_TIMEOUT,
        ) else {
            return;
        };
        // Where the jump is from, and the text the answer is about: an answer for a text
        // edited since points at the wrong place.
        let from = self.doc.selections().primary().head;
        let revision = self.doc.revision();
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                let locations = match result {
                    Ok(result) => protocol::locations(&result),
                    Err(err) if err.is_stale() => return,
                    Err(err) => {
                        this.message = Some(format!("Go to Definition failed: {err}").into());
                        cx.notify();
                        return;
                    }
                };
                if !this.doc.is_current(revision) {
                    return;
                }
                let Some(found) = locations.into_iter().next() else {
                    this.message = Some("No definition found".into());
                    cx.notify();
                    return;
                };
                let here = this
                    .uri()
                    .is_some_and(|uri| protocol::same_file(&found.uri, &uri));
                if here {
                    this.go_to(found.start, found.end, cx);
                    cx.emit(EditorEvent::Jumped(from));
                } else if let Some(path) = protocol::path_of(&found.uri) {
                    cx.emit(EditorEvent::Jumped(from));
                    cx.emit(EditorEvent::OpenLocation {
                        path,
                        start: found.start,
                        end: found.end,
                    });
                }
            });
        })
        .detach();
    }

    pub(crate) fn format_document(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let (Some(server), Some(uri)) = (self.server, self.uri()) else {
            self.message = Some("No language server for this file".into());
            cx.notify();
            return;
        };
        let formats = self.capabilities(cx).map(|caps| caps.formatting);
        if let Some(unavailable) = unavailable("Formatting", true, formats) {
            self.message = Some(unavailable);
            cx.notify();
            return;
        }
        self.commit_marked(cx);
        let indent = self.doc.indent();
        let Some(request) = self.lsp.read(cx).request_with(
            server,
            "textDocument/formatting",
            protocol::formatting_params(&uri, indent),
            FORMAT_TIMEOUT,
        ) else {
            self.message =
                Some("Formatting is unavailable because the language server isn't running".into());
            cx.notify();
            return;
        };
        let revision = self.doc.revision();
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                let edits = match result {
                    Ok(result) => protocol::text_edits(&result),
                    // The text moved on before it was done: the edits would be for an older one.
                    Err(err) if err.is_stale() => return,
                    Err(err) => {
                        this.message = Some(format!("Formatting failed: {err}").into());
                        cx.notify();
                        return;
                    }
                };
                // Edits for an older text, or one without the IME's preedit, would land in
                // the wrong places.
                if !this.doc.is_current(revision) {
                    return;
                }
                let changes = to_changes(&this.doc, &edits);
                // `apply_edits` refuses such a set as a whole; say so rather than do nothing.
                if overlapping(&changes) {
                    this.message = Some("Formatting returned overlapping edits".into());
                    cx.notify();
                    return;
                }
                this.edit(cx, |doc| ops::apply_edits(doc, changes));
            });
        })
        .detach();
    }

    fn step_problem(&mut self, forward: bool, cx: &mut Context<Self>) {
        let head = self.doc.selections().primary().head;
        let diagnostics = self.doc.diagnostics();
        let found = if forward {
            diagnostics
                .iter()
                .find(|diagnostic| diagnostic.range.start > head)
                .or_else(|| diagnostics.first())
        } else {
            diagnostics
                .iter()
                .rev()
                .find(|diagnostic| diagnostic.range.start < head)
                .or_else(|| diagnostics.last())
        };
        let Some(found) = found.cloned() else {
            self.message = Some("No problems".into());
            cx.notify();
            return;
        };
        self.select_and_center(found.range.start..found.range.start, cx);
        self.hover = Some(Hover {
            range: found.range.start..found.range.end.max(found.range.start + 1),
            text: problem_text(&found).into(),
        });
        cx.notify();
    }

    pub(crate) fn next_problem(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_problem(true, cx);
    }

    pub(crate) fn previous_problem(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_problem(false, cx);
    }

    /// Errors and warnings in the document, for the status bar.
    pub fn problem_counts(&self) -> (usize, usize) {
        let diagnostics = self.doc.diagnostics();
        (
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == Severity::Error)
                .count(),
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == Severity::Warning)
                .count(),
        )
    }

    // ── drawing ───────────────────────────────────────────────────────────────────────

    pub(crate) fn render_completion(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.completion.as_ref()?;
        let anchor = self.point_of(menu.start)?;
        let line_height = self.geometry?.line_height;
        let theme = cx.global::<Theme>();
        let colors = PopoverColors::of(theme);
        let rows = Rc::clone(&menu.shown);
        let selected = menu.selected;
        let count = rows.len();
        let height = MENU_ROW_HEIGHT * f(count.min(MENU_ROWS)) + px(8.);
        let list = uniform_list("completions", count, move |range, _, _| {
            range
                .map(|index| completion_row(index, &rows[index], index == selected, colors))
                .collect()
        })
        .track_scroll(menu.scroll.clone())
        .h(height - px(8.));
        Some(
            deferred(
                anchored()
                    .position(point(anchor.x - px(8.), anchor.y + line_height))
                    .child(
                        div()
                            .id("completion-menu")
                            .occlude()
                            .w(px(420.))
                            .h(height)
                            .p_1()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.bg)
                            .shadow_lg()
                            .text_size(px(12.5))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(list),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    pub(crate) fn render_hover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let hover = self.hover.as_ref()?;
        let anchor = self.point_of(hover.range.start)?;
        let geometry = self.geometry?;
        if !geometry
            .bounds
            .contains(&point(anchor.x.max(geometry.bounds.left()), anchor.y))
        {
            return None;
        }
        let colors = PopoverColors::of(cx.global::<Theme>());
        let font = cx.global::<crate::settings::Settings>().font_family.clone();
        Some(
            deferred(
                anchored()
                    .position(point(anchor.x, anchor.y + geometry.line_height))
                    .child(
                        div()
                            .id("hover")
                            .occlude()
                            .max_w(px(560.))
                            .max_h(px(320.))
                            .overflow_y_scroll()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.bg)
                            .shadow_lg()
                            .font_family(font)
                            .text_size(px(12.))
                            .text_color(colors.text)
                            .whitespace_normal()
                            .child(hover.text.clone()),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }
}

/// Why `feature` can't be asked of this file's server, if it can't: there is none
/// (`has_server`), it isn't running (`supported` is `None`), or it says it can't.
fn unavailable(feature: &str, has_server: bool, supported: Option<bool>) -> Option<SharedString> {
    match (has_server, supported) {
        (false, _) => Some("No language server for this file".into()),
        (true, None) => Some(
            format!("{feature} is unavailable because the language server isn't running").into(),
        ),
        (true, Some(false)) => {
            Some(format!("{feature} is unavailable: the language server doesn't support it").into())
        }
        (true, Some(true)) => None,
    }
}

/// Where a completion's edit, placed by the server in the text as it was when asked (the
/// cursor at `asked`), ends in the text now (the cursor at `head`): what it replaced after
/// the cursor is still after the cursor, however much was typed since. Never before the
/// cursor, so what was typed is replaced too; an end on another line is not honoured.
fn edit_end(doc: &Document, end: Position, asked: Position, head: usize) -> usize {
    if end.line != asked.line || end.character <= asked.character {
        return head;
    }
    let at = doc.to_server(head);
    let end = Position {
        line: at.line,
        character: at.character.saturating_add(end.character - asked.character),
    };
    doc.from_server(end).max(head)
}

/// Whether two of `changes` (sorted by start) replace the same text, which no order of
/// applying them makes sense of.
fn overlapping(changes: &[Change]) -> bool {
    changes
        .windows(2)
        .any(|pair| pair[0].range.end > pair[1].range.start)
}

/// The items matching `typed`, best first and at most [`MENU_LIMIT`]. Each is scored
/// against the query prepared once; only the ones listed get their label's matches found.
fn shown_rows(items: &[CompletionItem], typed: &str) -> Rc<[Row]> {
    let query = fuzzy::Query::new(typed);
    let mut matched: Vec<(i64, usize, Vec<usize>)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let (score, positions) = query.score(&item.filter_text)?;
            Some((score, index, positions))
        })
        .collect();
    if query.is_empty() {
        matched.sort_by(|a, b| items[a.1].sort_text.cmp(&items[b.1].sort_text));
    } else {
        matched.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| items[a.1].sort_text.cmp(&items[b.1].sort_text))
        });
    }
    matched.truncate(MENU_LIMIT);
    matched
        .into_iter()
        .map(|(_, index, positions)| {
            let item = &items[index];
            let positions = if item.label == item.filter_text {
                positions
            } else {
                query
                    .score(&item.label)
                    .map(|(_, positions)| positions)
                    .unwrap_or_default()
            };
            Row {
                index,
                label: item.label.clone().into(),
                positions,
                detail: item.detail.clone().unwrap_or_default().into(),
                kind: kind_label(item.kind),
            }
        })
        .collect()
}

/// A server's edits as changes against the current text, sorted by where they start, with
/// their breaks as the document holds them (a formatter's `\r\n` becomes `\n`), so lengths
/// measured from them are what lands.
fn to_changes(doc: &Document, edits: &[protocol::TextEdit]) -> Vec<Change> {
    let mut changes: Vec<Change> = edits
        .iter()
        .map(|edit| Change {
            range: doc.from_server(edit.start)..doc.from_server(edit.end),
            text: normalize_breaks(&edit.text),
        })
        .collect();
    changes.sort_by_key(|change| (change.range.start, change.range.end));
    changes
}

/// A completion's extra edits as changes, keeping only those clear of the word being
/// completed (the server placed them in the text as it was when it was asked, and only
/// text before the word is sure to be unchanged since).
fn extra_edits(doc: &Document, edits: &[protocol::TextEdit], start: usize) -> Vec<Change> {
    let mut changes = to_changes(doc, edits);
    changes.retain(|change| change.range.start <= change.range.end && change.range.end <= start);
    changes
}

#[derive(Clone, Copy)]
struct PopoverColors {
    bg: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    selected: Hsla,
    accent: Hsla,
}

impl PopoverColors {
    fn of(theme: &Theme) -> Self {
        Self {
            bg: theme.popover_bg,
            border: theme.divider,
            text: theme.chrome_text,
            muted: theme.muted,
            selected: theme.selected,
            accent: theme.accent,
        }
    }
}

fn completion_row(index: usize, row: &Row, selected: bool, colors: PopoverColors) -> AnyElement {
    let mut pieces: Vec<AnyElement> = Vec::new();
    let mut run = String::new();
    let mut run_matched = false;
    for (at, ch) in row.label.chars().enumerate() {
        let matched = row.positions.contains(&at);
        if matched != run_matched && !run.is_empty() {
            pieces.push(label_piece(std::mem::take(&mut run), run_matched, colors));
        }
        run_matched = matched;
        run.push(ch);
    }
    if !run.is_empty() {
        pieces.push(label_piece(run, run_matched, colors));
    }
    div()
        .id(index)
        .w_full()
        .h(MENU_ROW_HEIGHT)
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .rounded_sm()
        .when(selected, |row| row.bg(colors.selected))
        .child(
            div()
                .w(px(34.))
                .flex_none()
                .text_size(px(10.))
                .text_color(colors.muted)
                .child(row.kind),
        )
        .child(div().flex().flex_none().children(pieces))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_right()
                .text_color(colors.muted)
                .child(row.detail.clone()),
        )
        .into_any_element()
}

fn label_piece(text: String, matched: bool, colors: PopoverColors) -> AnyElement {
    div()
        .text_color(if matched { colors.accent } else { colors.text })
        .child(text)
        .into_any_element()
}

/// Whether pulled diagnostics asked for at `revision` still fit the text: nothing was
/// edited since. Unlike a completion's or a format's edits they may land during an IME
/// composition, since setting them maps their positions past the preedit; checking
/// [`Document::is_current`] instead would drop every pull made while composing.
fn pulled_still_fit(doc: &Document, revision: u64) -> bool {
    doc.revision() == revision
}

/// How a problem reads in a hover: its message, then who says it (`unused variable (rustc)`).
fn problem_text(diagnostic: &Diagnostic) -> String {
    match &diagnostic.source {
        Some(source) => format!("{} ({source})", diagnostic.message),
        None => diagnostic.message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, Task, TestAppContext, VisualTestContext};
    use kiled_core::{
        lsp::protocol::TextEdit,
        selection::{Selection, Selections},
        text::Indent,
    };

    use super::*;
    use crate::editor::tests::editor_with;

    #[test]
    fn a_problem_should_read_as_its_message_then_its_source() {
        let problem = |source: Option<&str>| Diagnostic {
            range: 0..1,
            severity: Severity::Error,
            message: "unused variable".into(),
            source: source.map(Into::into),
        };
        assert_eq!(
            [
                problem_text(&problem(Some("rustc"))),
                problem_text(&problem(None))
            ],
            ["unused variable (rustc)", "unused variable"]
        );
    }

    fn item(label: &str, edit: Option<TextEdit>) -> CompletionItem {
        CompletionItem {
            label: label.into(),
            detail: None,
            kind: None,
            filter_text: label.into(),
            sort_text: label.into(),
            insert_text: label.into(),
            edit,
            additional: Vec::new(),
            raw: serde_json::Value::Null,
        }
    }

    fn at(character: u32) -> Position {
        Position { line: 0, character }
    }

    fn text(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> String {
        editor.read_with(cx, |editor, _| editor.doc.rope().to_string())
    }

    /// The cursor at `offset`, and the server asked there.
    fn ask_at(editor: &Entity<Editor>, offset: usize, cx: &mut VisualTestContext) -> Asked {
        editor.update(cx, |editor, _| {
            editor
                .doc
                .set_selections(Selections::single(Selection::cursor(offset)));
            Asked {
                start: editor.typed_word().0,
                at: editor.doc.to_server(offset),
            }
        })
    }

    fn arrive(
        editor: &Entity<Editor>,
        asked: Asked,
        items: Vec<CompletionItem>,
        cx: &mut VisualTestContext,
    ) {
        editor.update(cx, |editor, cx| {
            editor.completion_arrived(asked, items, false, cx);
        });
    }

    fn accept(editor: &Entity<Editor>, cx: &mut VisualTestContext) {
        editor.update_in(cx, |editor, window, cx| {
            editor.completion_accept(window, cx);
        });
    }

    #[gpui::test]
    fn late_reply_after_space_should_not_open_menu(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("x", None, cx);
        let asked = ask_at(&editor, 1, cx);
        cx.simulate_input(" ");
        arrive(&editor, asked, vec![item("xyz", None)], cx);
        let open = editor.read_with(cx, |editor, _| editor.completion.is_some());
        cx.simulate_keystrokes("enter");
        assert_eq!((open, text(&editor, cx)), (false, "x \n".to_owned()));
    }

    #[gpui::test]
    fn late_reply_in_the_same_word_should_narrow_to_what_was_typed(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("p", None, cx);
        let asked = ask_at(&editor, 1, cx);
        cx.simulate_input("r");
        arrive(
            &editor,
            asked,
            vec![item("pub", None), item("print", None)],
            cx,
        );
        let shown: Vec<String> = editor.read_with(cx, |editor, _| {
            editor.completion.as_ref().map_or_else(Vec::new, |menu| {
                menu.shown.iter().map(|row| row.label.to_string()).collect()
            })
        });
        assert_eq!(shown, vec!["print".to_owned()]);
    }

    #[gpui::test]
    fn leaving_the_word_should_drop_a_request_still_out(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("x", None, cx);
        editor.update(cx, |editor, _| {
            editor
                .doc
                .set_selections(Selections::single(Selection::cursor(1)));
            editor.completion_task = Some(Task::ready(()));
        });
        cx.simulate_input("y");
        let kept = editor.read_with(cx, |editor, _| editor.completion_task.is_some());
        cx.simulate_input(" ");
        let dropped = editor.read_with(cx, |editor, _| editor.completion_task.is_none());
        assert!(kept && dropped);
    }

    #[gpui::test]
    fn accepting_should_replace_the_rest_of_the_word_the_server_named(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("print\n", None, cx);
        let edit = Some(TextEdit {
            start: at(0),
            end: at(5),
            text: "println!".into(),
        });
        let mut println = item("println!", edit);
        println.filter_text = "print".into();
        let asked = ask_at(&editor, 3, cx);
        arrive(&editor, asked, vec![println.clone()], cx);
        accept(&editor, cx);
        let at_once = text(&editor, cx);
        // Typed while the server thought: `prin|nt`, and the server's range is a char short.
        editor.update(cx, |editor, cx| {
            editor.doc = Document::new("print\n", None, Indent::default());
            editor.completion = None;
            cx.notify();
        });
        let asked = ask_at(&editor, 3, cx);
        cx.simulate_input("n");
        arrive(&editor, asked, vec![println], cx);
        accept(&editor, cx);
        let head = editor.read_with(cx, |editor, _| editor.doc.selections().primary().head);
        assert_eq!(
            (at_once, text(&editor, cx), head),
            ("println!\n".to_owned(), "println!\n".to_owned(), 8)
        );
    }

    #[gpui::test]
    fn accepting_text_with_crs_should_put_the_cursor_after_it(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("f x", None, cx);
        let mut snippet = item("fn", None);
        snippet.insert_text = "fn a() {\r\n}".into();
        let asked = ask_at(&editor, 1, cx);
        arrive(&editor, asked, vec![snippet], cx);
        accept(&editor, cx);
        let head = editor.read_with(cx, |editor, _| editor.doc.selections().primary().head);
        assert_eq!((text(&editor, cx), head), ("fn a() {\n} x".to_owned(), 10));
    }

    #[test]
    fn shown_rows_should_cap_the_list() {
        let items: Vec<CompletionItem> = (0..1000).map(|n| item(&format!("a{n}"), None)).collect();
        assert_eq!(shown_rows(&items, "a").len(), MENU_LIMIT);
    }

    #[test]
    fn overlapping_should_tell_overlaps_from_shared_insert_points() {
        let change = |range: Range<usize>| Change {
            range,
            text: String::new(),
        };
        assert!(!overlapping(&[change(0..2), change(2..2), change(2..4)]));
        assert!(overlapping(&[change(0..3), change(2..4)]));
    }

    #[test]
    fn unavailable_should_say_why() {
        assert_eq!(unavailable("Hover", true, Some(true)), None);
        assert_eq!(
            unavailable("Hover", true, Some(false)).map(String::from),
            Some("Hover is unavailable: the language server doesn't support it".to_owned())
        );
        assert_eq!(
            unavailable("Hover", false, None).map(String::from),
            Some("No language server for this file".to_owned())
        );
    }

    #[test]
    fn to_changes_should_place_edits_around_a_preedit() {
        let mut doc = Document::new("ab", None, Indent::default());
        doc.set_selections(Selections::single(Selection::cursor(1)));
        doc.set_marked(None, "zh", None);
        // The server's text is `ab`: its offset 2 is after the preedit here.
        let changes = to_changes(&doc, &[text_edit(2, 2, "!\r\n")]);
        assert_eq!(
            changes
                .iter()
                .map(|change| (change.range.clone(), change.text.clone()))
                .collect::<Vec<_>>(),
            vec![(4..4, "!\n".to_owned())]
        );
    }

    #[test]
    fn pulled_diagnostics_should_land_during_a_composition_but_not_after_an_edit() {
        let mut doc = Document::new("ab", None, Indent::default());
        let revision = doc.revision();
        doc.set_selections(Selections::single(Selection::cursor(1)));
        doc.set_marked(None, "zh", None);
        let composing = pulled_still_fit(&doc, revision);
        doc.commit_marked();
        assert_eq!((composing, pulled_still_fit(&doc, revision)), (true, false));
    }

    fn text_edit(start: u32, end: u32, text: &str) -> TextEdit {
        TextEdit {
            start: Position {
                line: 0,
                character: start,
            },
            end: Position {
                line: 0,
                character: end,
            },
            text: text.into(),
        }
    }

    #[test]
    fn extra_edits_should_keep_only_edits_before_the_word_sorted() {
        let doc = Document::new("hello world", None, Indent::default());
        let edits = vec![
            text_edit(5, 5, "!"),
            text_edit(0, 0, "use "),
            text_edit(8, 9, "X"),
            text_edit(3, 2, "bad"),
        ];
        let kept: Vec<(Range<usize>, String)> = extra_edits(&doc, &edits, 6)
            .iter()
            .map(|change| (change.range.clone(), change.text.clone()))
            .collect();
        assert_eq!(
            kept,
            vec![(0..0, "use ".to_owned()), (5..5, "!".to_owned())]
        );
    }

    #[gpui::test]
    fn format_document_should_say_when_there_is_no_server(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("fn main() {}\n", None, cx);
        cx.simulate_keystrokes("shift-alt-f");
        let message = editor.read_with(cx, |editor, _| {
            editor.message.clone().map(|m| m.to_string())
        });
        assert_eq!(message.as_deref(), Some("No language server for this file"));
    }

    #[gpui::test]
    fn trigger_suggest_should_say_when_there_is_no_server(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("fn main() {}\n", None, cx);
        cx.simulate_keystrokes("ctrl-space");
        let message = editor.read_with(cx, |editor, _| {
            editor.message.clone().map(|m| m.to_string())
        });
        assert_eq!(message.as_deref(), Some("No language server for this file"));
    }
}
