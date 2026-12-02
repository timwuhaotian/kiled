//! The find bar (Cmd-F) and Replace (Cmd-Alt-F), over the top right of an editor, as
//! VS Code has them (DESIGN.md §4.5).

use std::ops::Range;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, Focusable, Hsla, KeyBinding, SharedString,
    Subscription, Window, actions, div, prelude::*, px,
};
use kiled_core::{
    edit::Change,
    movement, ops,
    search::{Compiled, MATCH_LIMIT, Query},
    text::is_word_char,
};

use crate::{
    editor::{self, Editor},
    text_field::{FieldEvent, TextField},
    theme::Theme,
};

actions!(
    find,
    [
        ToggleCase,
        ToggleWord,
        ToggleRegex,
        ReplaceAll,
        NextField,
        PreviousField
    ]
);

/// The find bar's keys; fixed, and live while one of its fields has focus.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("FindBar");
    vec![
        KeyBinding::new("cmd-f", editor::Find, cx),
        KeyBinding::new("cmd-alt-f", editor::Replace, cx),
        KeyBinding::new("shift-enter", editor::FindPrevious, cx),
        KeyBinding::new("cmd-g", editor::FindNext, cx),
        KeyBinding::new("cmd-shift-g", editor::FindPrevious, cx),
        KeyBinding::new("cmd-alt-c", ToggleCase, cx),
        KeyBinding::new("cmd-alt-w", ToggleWord, cx),
        KeyBinding::new("cmd-alt-r", ToggleRegex, cx),
        KeyBinding::new("cmd-enter", ReplaceAll, cx),
        KeyBinding::new("tab", NextField, cx),
        KeyBinding::new("shift-tab", PreviousField, cx),
    ]
}

/// What the matches were found in: the revision, and the preedit's range and text.
type Searched = (u64, Option<(Range<usize>, String)>);

/// An open find bar and its matches.
pub struct FindBar {
    query: Entity<TextField>,
    replacement: Entity<TextField>,
    replacing: bool,
    options: Query,
    /// Every match, in order, as of `searched`.
    pub(crate) matches: Vec<Range<usize>>,
    /// The match the editor's selection is on.
    pub(crate) current: Option<usize>,
    error: Option<SharedString>,
    /// The query as last compiled and what it compiled to, kept so that an edit doesn't
    /// compile it again: only a new query or option does.
    compiled: Option<(Query, Option<Compiled>)>,
    /// The text the matches are of: its revision, and where the IME's preedit was in it
    /// and what it said (which change the text without a new revision; picking another
    /// candidate of the same length changes only the last).
    searched: Option<Searched>,
    _subscriptions: Vec<Subscription>,
}

impl Editor {
    /// Cmd-F (or Cmd-Alt-F with `replace`): opens the bar, or focuses it, seeded with the
    /// selection when it is on one line, else with the word at the cursor, as VS Code does.
    pub(crate) fn open_find(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        let primary = *self.doc.selections().primary();
        let rope = self.doc.rope();
        let seed = if primary.is_empty() {
            let word = movement::word_at(rope, primary.head);
            rope.get_char(word.start)
                .is_some_and(is_word_char)
                .then(|| rope.slice(word).to_string())
        } else {
            Some(rope.slice(primary.range()).to_string())
        }
        .filter(|text| !text.contains('\n'));
        if self.find.is_none() {
            let query = cx.new(|cx| {
                TextField::new(seed.as_deref().unwrap_or_default(), window, cx)
                    .with_placeholder("Find")
            });
            let replacement =
                cx.new(|cx| TextField::new("", window, cx).with_placeholder("Replace"));
            let subscriptions = vec![
                cx.subscribe_in(&query, window, Self::query_event),
                cx.subscribe_in(&replacement, window, Self::replacement_event),
            ];
            self.find = Some(FindBar {
                query,
                replacement,
                replacing: replace,
                options: Query::default(),
                matches: Vec::new(),
                current: None,
                error: None,
                compiled: None,
                searched: None,
                _subscriptions: subscriptions,
            });
        }
        let Some(find) = &mut self.find else {
            return;
        };
        find.replacing |= replace;
        if let Some(seed) = seed {
            find.query.update(cx, |field, cx| field.set_text(&seed, cx));
            find.searched = None;
        }
        let field = if replace && !find.query.read(cx).text().is_empty() {
            find.replacement.clone()
        } else {
            find.query.clone()
        };
        field.update(cx, TextField::select_all);
        window.focus(&field.focus_handle(cx));
        self.refresh_find(cx);
        cx.notify();
    }

    pub(crate) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn query_event(
        &mut self,
        _: &Entity<TextField>,
        event: &FieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            FieldEvent::Changed(_) => {
                if let Some(find) = &mut self.find {
                    find.searched = None;
                }
                // As VS Code does, the selection follows the first match from the cursor.
                self.refresh_find(cx);
                self.select_match(true, true, cx);
            }
            FieldEvent::Confirmed(_) => self.find_step(true, window, cx),
            FieldEvent::Cancelled => self.close_find(window, cx),
            FieldEvent::Blurred => {}
        }
    }

    fn replacement_event(
        &mut self,
        _: &Entity<TextField>,
        event: &FieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            FieldEvent::Confirmed(_) => self.replace_one(cx),
            FieldEvent::Cancelled => self.close_find(window, cx),
            FieldEvent::Changed(_) | FieldEvent::Blurred => {}
        }
    }

    /// Finds again when the query, its options or the text changed, and works out which
    /// match the selection is on (which changes as the cursor moves, without an edit).
    pub(crate) fn refresh_find(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        let typed = find.query.read(cx).text();
        let stale = find.compiled.as_ref().is_none_or(|(query, _)| {
            query.text != typed
                || query.case_sensitive != find.options.case_sensitive
                || query.whole_word != find.options.whole_word
                || query.regex != find.options.regex
        });
        if stale {
            let query = Query {
                text: typed.to_owned(),
                ..find.options.clone()
            };
            let compiled = match query.compiled() {
                Ok(compiled) => {
                    find.error = None;
                    compiled
                }
                Err(err) => {
                    find.error = Some(err.lines().last().unwrap_or("invalid").to_owned().into());
                    None
                }
            };
            find.compiled = Some((query, compiled));
            find.searched = None;
        }
        let marked = self.doc.marked().map(|range| {
            let text = self.doc.rope().slice(range.clone()).to_string();
            (range, text)
        });
        let text = (self.doc.revision(), marked);
        if find.searched.as_ref() != Some(&text) {
            find.searched = Some(text);
            find.matches = match find
                .compiled
                .as_ref()
                .and_then(|(_, compiled)| compiled.as_ref())
            {
                Some(compiled) => compiled.find_all(self.doc.rope()),
                None => Vec::new(),
            };
        }
        let primary = self.doc.selections().primary().range();
        find.current = find
            .matches
            .binary_search_by(|found| (found.start, found.end).cmp(&(primary.start, primary.end)))
            .ok();
    }

    /// Selects the next match after the selection (or before it), wrapping around. With
    /// `from_start`, a match starting at the selection counts, as while typing the query.
    fn select_match(&mut self, forward: bool, from_start: bool, cx: &mut Context<Self>) {
        let primary = self.doc.selections().primary().range();
        let Some(find) = &mut self.find else {
            return;
        };
        if find.matches.is_empty() {
            find.current = None;
            cx.notify();
            return;
        }
        let index = if forward {
            let from = if from_start {
                primary.start
            } else {
                primary.end
            };
            let after = find
                .matches
                .partition_point(|found| found.start < from || (!from_start && *found == primary));
            after % find.matches.len()
        } else {
            let before = find
                .matches
                .partition_point(|found| found.start < primary.start);
            before.checked_sub(1).unwrap_or(find.matches.len() - 1)
        };
        find.current = Some(index);
        let found = find.matches[index].clone();
        ops::select_range(&mut self.doc, found);
        self.moved(cx);
    }

    /// Cmd-G / Cmd-Shift-G, Enter / Shift-Enter in the bar.
    pub(crate) fn find_step(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            self.open_find(false, window, cx);
            return;
        }
        self.refresh_find(cx);
        self.select_match(forward, false, cx);
    }

    fn toggle(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Query)) {
        if let Some(find) = &mut self.find {
            f(&mut find.options);
        }
        self.refresh_find(cx);
        cx.notify();
    }

    /// Tab / Shift-Tab: between the Find and Replace fields while Replace shows.
    fn switch_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = &self.find else {
            return;
        };
        if !find.replacing {
            return;
        }
        let field = if find.query.focus_handle(cx).is_focused(window) {
            find.replacement.clone()
        } else {
            find.query.clone()
        };
        field.update(cx, TextField::select_all);
        window.focus(&field.focus_handle(cx));
    }

    /// Enter in the Replace field: the current match is replaced, and the next selected.
    fn replace_one(&mut self, cx: &mut Context<Self>) {
        self.refresh_find(cx);
        let current = self
            .find
            .as_ref()
            .and_then(|find| find.current.and_then(|index| find.matches.get(index)))
            .cloned();
        let Some(found) = current else {
            self.select_match(true, false, cx);
            return;
        };
        let Some(find) = &mut self.find else {
            return;
        };
        let template = find.replacement.read(cx).text();
        let Some(text) = find
            .compiled
            .as_mut()
            .and_then(|(_, compiled)| compiled.as_mut())
            .map(|compiled| compiled.replacement(self.doc.rope(), &found, template))
        else {
            return;
        };
        let was_empty = found.is_empty();
        self.edit(cx, |doc| ops::replace_range(doc, found, &text));
        self.refresh_find(cx);
        // After an empty match (`$`, say) the cursor can sit on the same match again; step
        // past it rather than replacing at the same spot forever.
        self.select_match(true, !was_empty, cx);
    }

    /// Every match replaced, as one undo step: all of them, not just the ones counted.
    fn replace_all(&mut self, cx: &mut Context<Self>) {
        self.refresh_find(cx);
        let Some(find) = &mut self.find else {
            return;
        };
        let template = find.replacement.read(cx).text();
        let changes: Vec<Change> = find
            .compiled
            .as_mut()
            .and_then(|(_, compiled)| compiled.as_mut())
            .map(|compiled| compiled.replace_all(self.doc.rope(), template))
            .unwrap_or_default()
            .into_iter()
            .map(|(range, text)| Change { range, text })
            .collect();
        if changes.is_empty() {
            return;
        }
        self.edit(cx, |doc| ops::apply_edits(doc, changes));
        self.refresh_find(cx);
    }

    pub(crate) fn render_find(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let find = self.find.as_ref()?;
        let theme = cx.global::<Theme>();
        let colors = BarColors {
            bg: theme.popover_bg,
            border: theme.divider,
            field: theme.editor_bg,
            text: theme.chrome_text,
            muted: theme.muted,
            on: theme.accent,
            hover: theme.hover,
            error: theme.failure,
        };
        let count = find.summary(find.query.read(cx).text().is_empty());
        let toggles = option_toggles(&find.options, colors, cx);
        let find_row = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                bar_button(
                    "find-expand",
                    if find.replacing { "▾" } else { "▸" },
                    colors,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    if let Some(find) = &mut this.find {
                        find.replacing = !find.replacing;
                    }
                    cx.notify();
                })),
            )
            .child(field_box(&find.query, colors))
            .child(toggles)
            .child(
                div()
                    .w(px(78.))
                    .text_size(px(11.))
                    .text_color(if find.error.is_some() {
                        colors.error
                    } else {
                        colors.muted
                    })
                    .truncate()
                    .child(count),
            )
            .child(bar_button("find-previous", "↑", colors).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.find_step(false, window, cx)),
            ))
            .child(bar_button("find-next", "↓", colors).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.find_step(true, window, cx)),
            ))
            .child(bar_button("find-close", "×", colors).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.close_find(window, cx)),
            ));
        let replace_row = find
            .replacing
            .then(|| replace_row(&find.replacement, colors, cx));
        Some(
            div()
                .id("find-bar")
                .key_context("FindBar")
                // Clicks on the bar stay on the bar, not the text beneath it.
                .occlude()
                .absolute()
                .top(px(6.))
                .right(px(18.))
                .p_1()
                .flex()
                .flex_col()
                .gap_1()
                .rounded_md()
                .border_1()
                .border_color(colors.border)
                .bg(colors.bg)
                .shadow_md()
                .text_size(px(12.))
                .text_color(colors.text)
                .on_action(cx.listener(|this, _: &ToggleCase, _, cx| {
                    this.toggle(cx, |query| query.case_sensitive = !query.case_sensitive);
                }))
                .on_action(cx.listener(|this, _: &ToggleWord, _, cx| {
                    this.toggle(cx, |query| query.whole_word = !query.whole_word);
                }))
                .on_action(cx.listener(|this, _: &ToggleRegex, _, cx| {
                    this.toggle(cx, |query| query.regex = !query.regex);
                }))
                .on_action(cx.listener(|this, _: &ReplaceAll, _, cx| this.replace_all(cx)))
                .on_action(cx.listener(|this, _: &NextField, window, cx| {
                    this.switch_field(window, cx);
                }))
                .on_action(cx.listener(|this, _: &PreviousField, window, cx| {
                    this.switch_field(window, cx);
                }))
                .child(find_row)
                .children(replace_row)
                .into_any_element(),
        )
    }
}

impl FindBar {
    /// "3 of 12", an empty-query prompt, "No results", or why the regex is invalid.
    fn summary(&self, query_empty: bool) -> SharedString {
        match (&self.error, self.matches.len(), self.current) {
            (Some(error), _, _) => error.clone(),
            (None, 0, _) if query_empty => "Type to find".into(),
            (None, 0, _) => "No results".into(),
            (None, count, current) => {
                let total = if count >= MATCH_LIMIT {
                    format!("{count}+")
                } else {
                    count.to_string()
                };
                match current {
                    Some(index) => format!("{} of {total}", index + 1).into(),
                    None => format!("{total} found").into(),
                }
            }
        }
    }
}

/// The Replace field and its buttons.
fn replace_row(
    field: &Entity<TextField>,
    colors: BarColors,
    cx: &mut Context<Editor>,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .pl(px(22.))
        .child(field_box(field, colors))
        .child(
            bar_button("replace-one", "Replace", colors)
                .debug_selector(|| "replace-one".to_owned())
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.replace_one(cx))),
        )
        .child(
            bar_button("replace-all", "Replace All", colors)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.replace_all(cx))),
        )
}

/// Match Case, Match Whole Word and Use Regular Expression.
fn option_toggles(options: &Query, colors: BarColors, cx: &mut Context<Editor>) -> gpui::Div {
    div()
        .flex()
        .gap(px(2.))
        .child(
            toggle("find-case", "Aa", options.case_sensitive, colors).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.toggle(cx, |query| query.case_sensitive = !query.case_sensitive);
                },
            )),
        )
        .child(
            toggle("find-word", "ab", options.whole_word, colors).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.toggle(cx, |query| query.whole_word = !query.whole_word);
                },
            )),
        )
        .child(
            toggle("find-regex", ".*", options.regex, colors).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| this.toggle(cx, |query| query.regex = !query.regex),
            )),
        )
}

#[derive(Clone, Copy)]
struct BarColors {
    bg: Hsla,
    border: Hsla,
    field: Hsla,
    text: Hsla,
    muted: Hsla,
    on: Hsla,
    hover: Hsla,
    error: Hsla,
}

fn field_box(field: &Entity<TextField>, colors: BarColors) -> impl IntoElement {
    div()
        .w(px(200.))
        .h(px(24.))
        .px_2()
        .flex()
        .items_center()
        .rounded_sm()
        .border_1()
        .border_color(colors.border)
        .bg(colors.field)
        .child(field.clone())
}

fn bar_button(
    id: &'static str,
    label: &'static str,
    colors: BarColors,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(22.))
        .min_w(px(22.))
        .px_1()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .cursor_pointer()
        .text_color(colors.text)
        .hover(|style| style.bg(colors.hover))
        .child(label)
}

fn toggle(
    id: &'static str,
    label: &'static str,
    on: bool,
    colors: BarColors,
) -> gpui::Stateful<gpui::Div> {
    bar_button(id, label, colors)
        .text_size(px(11.))
        .when(on, |button| {
            button
                .border_1()
                .border_color(colors.on)
                .text_color(colors.on)
        })
        .when(!on, |button| button.text_color(colors.muted))
}

#[cfg(test)]
mod tests {
    use gpui::{EntityInputHandler, Modifiers, TestAppContext, point};
    use kiled_core::ops;

    use crate::editor::tests::editor_with;

    #[gpui::test]
    fn cmd_f_should_find_as_you_type_and_enter_step_through(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("foo bar foo baz foo", None, cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("foo");
        let first = editor.read_with(cx, |editor, _| editor.doc.selections().primary().range());
        cx.simulate_keystrokes("enter enter");
        let third = editor.read_with(cx, |editor, _| editor.doc.selections().primary().range());
        cx.simulate_keystrokes("shift-enter");
        let back = editor.read_with(cx, |editor, _| editor.doc.selections().primary().range());
        assert_eq!((first, third, back), (0..3, 16..19, 8..11));
    }

    // Tests that type a query start on an empty line: on a word, Cmd-F seeds the query
    // from it.
    #[gpui::test]
    fn replace_all_should_be_one_undo_step(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("\na1 a2 a3", None, cx);
        cx.simulate_keystrokes("cmd-alt-f");
        cx.simulate_input("a");
        cx.simulate_keystrokes("cmd-alt-f");
        cx.simulate_input("b");
        cx.simulate_keystrokes("cmd-enter");
        let replaced = editor.read_with(cx, |editor, _| editor.doc.rope().to_string());
        cx.simulate_keystrokes("escape cmd-z");
        let undone = editor.read_with(cx, |editor, _| editor.doc.rope().to_string());
        assert_eq!(
            (replaced, undone),
            ("\nb1 b2 b3".to_owned(), "\na1 a2 a3".to_owned())
        );
    }

    #[gpui::test]
    fn clicking_replace_should_replace_the_current_match(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("\nfoo bar foo", None, cx);
        cx.simulate_keystrokes("cmd-alt-f");
        cx.simulate_input("foo");
        cx.simulate_keystrokes("cmd-alt-f");
        cx.simulate_input("x");
        cx.run_until_parked();
        let button = cx.debug_bounds("replace-one").expect("the Replace button");
        let at = point(button.center().x, button.center().y);
        cx.simulate_click(at, Modifiers::none());
        let text = editor.read_with(cx, |editor, _| editor.doc.rope().to_string());
        assert_eq!(text, "\nx bar foo");
    }

    #[gpui::test]
    fn the_counter_should_follow_the_cursor_without_an_edit(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("foo foo foo", None, cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("foo");
        let current = editor.update(cx, |editor, cx| {
            ops::select_range(&mut editor.doc, 8..11);
            editor.refresh_find(cx);
            editor.find.as_ref().and_then(|find| find.current)
        });
        assert_eq!(current, Some(2));
    }

    #[gpui::test]
    fn cmd_f_should_seed_from_the_word_at_the_cursor(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("let alpha = beta;", None, cx);
        editor.update(cx, |editor, _| ops::select_range(&mut editor.doc, 13..13));
        cx.simulate_keystrokes("cmd-f enter");
        let (query, selected) = editor.read_with(cx, |editor, cx| {
            let find = editor.find.as_ref().expect("the find bar");
            (
                find.query.read(cx).text().to_owned(),
                editor.doc.selections().primary().range(),
            )
        });
        assert_eq!((query.as_str(), selected), ("beta", 12..16));
    }

    #[gpui::test]
    fn tab_should_move_between_find_and_replace(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("\na1 a2", None, cx);
        cx.simulate_keystrokes("cmd-alt-f");
        cx.simulate_input("a");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("b");
        cx.simulate_keystrokes("shift-tab");
        cx.simulate_input("a1");
        cx.simulate_keystrokes("tab cmd-enter");
        let text = editor.read_with(cx, |editor, _| editor.doc.rope().to_string());
        assert_eq!(text, "\nb a2");
    }

    #[gpui::test]
    fn picking_another_preedit_of_the_same_length_should_find_again(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("ab ", None, cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("y");
        let found = editor.update_in(cx, |editor, window, cx| {
            ops::select_range(&mut editor.doc, 3..3);
            editor.replace_and_mark_text_in_range(None, "x", None, window, cx);
            editor.refresh_find(cx);
            editor.replace_and_mark_text_in_range(None, "y", None, window, cx);
            editor.refresh_find(cx);
            editor.find.as_ref().map(|find| find.matches.clone())
        });
        let found = found.unwrap_or_default();
        assert_eq!((found.len(), found.first()), (1, Some(&(3..4))));
    }
}
