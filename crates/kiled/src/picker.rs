//! The Quick Open box, as VS Code has it: files (Cmd-P), commands after `>` (Cmd-Shift-P)
//! and a line after `:` (Ctrl-G) (DESIGN.md §7). The files opened lately come first, so
//! Enter with nothing typed goes back to the previous one. A path starting with `~` or `/`
//! lists what matches it, best first, as you type, so it can be completed step by step, and opens
//! any file on the Mac, after `>` too.

use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{self, AtomicU64},
    },
};

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    KeyBinding, ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, Window,
    actions, div, prelude::*, px, uniform_list,
};
use kiled_core::{files, fuzzy};

use crate::{
    keymap::{self, Command},
    text_field::{FieldEvent, TextField},
    theme::Theme,
};

actions!(picker, [SelectNext, SelectPrevious]);

/// The list's keys; fixed, and live while the box is open.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("Picker");
    vec![
        KeyBinding::new("down", SelectNext, cx),
        KeyBinding::new("ctrl-n", SelectNext, cx),
        KeyBinding::new("up", SelectPrevious, cx),
        KeyBinding::new("ctrl-p", SelectPrevious, cx),
    ]
}

/// Rows shown before the list scrolls; files beyond the best matches aren't listed.
const ROWS: usize = 12;
const SHOWN_LIMIT: usize = 300;
const ROW_HEIGHT: f32 = 26.;
/// What a recent file scores on top of its match: ahead of an equally good file, behind a
/// clearly better one (a word start is worth as much).
const RECENT_BONUS: i64 = 16;
/// Files from which Quick Open scores off the main thread: scoring 200k paths takes tens of
/// milliseconds, a dropped frame or more per key, while a few thousand take well under one
/// and are ranked at once, so a small folder's list never lags a key behind.
const BACKGROUND_FROM: usize = 5_000;
/// Candidates scored between checks that the query is still the one typed.
const CANCEL_EVERY: usize = 1_024;

/// The files Quick Open searches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Files {
    /// The folder's files, relative to it and sorted; empty with no folder open, and until
    /// the folder has been listed.
    pub project: Arc<Vec<PathBuf>>,
    /// Files opened lately, the latest first: relative to the folder when in it, else
    /// absolute.
    pub recent: Vec<PathBuf>,
    /// The folder is being listed; `project` is what the last listing found.
    pub listing: bool,
    /// A folder is open.
    pub folder: bool,
}

/// What was chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerEvent {
    /// A file, relative to the folder, or absolute when a path was typed.
    Open(PathBuf),
    Run(Command),
    /// A line, 1-based, and a column if typed (`:12:5`).
    GoToLine(usize, Option<usize>),
    Dismissed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Files,
    Path,
    Commands,
    Line,
}

fn mode_of(query: &str) -> (Mode, &str) {
    let (mode, rest) = if let Some(rest) = query.strip_prefix('>') {
        (Mode::Commands, rest.trim_start())
    } else if let Some(rest) = query.strip_prefix(':') {
        (Mode::Line, rest.trim())
    } else {
        (Mode::Files, query.trim())
    };
    // No project file or command title starts with these, so a path typed after `>` opens
    // as well.
    if mode != Mode::Line && rest.starts_with(['~', '/']) {
        (Mode::Path, rest.trim())
    } else {
        (mode, rest)
    }
}

/// The prefix that opened the box `query` is in: `>`, `:` or nothing. A path typed in the
/// file box keeps it the file box.
fn prefix_of(query: &str) -> &'static str {
    match query.chars().next() {
        Some('>') => ">",
        Some(':') => ":",
        _ => "",
    }
}

/// The file a typed path names, canonical as the command line opens it, so a file is open
/// once however it was reached.
fn file_at(text: &str) -> Option<PathBuf> {
    let path = files::expand_home(text);
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    path.is_file().then_some(path)
}

/// Entries listed at once in path completion; a folder rarely holds more worth typing.
const PATH_LIMIT: usize = 50;

/// A typed path split into the folder to list, the unfinished name in it, and the
/// folder as typed, to complete a chosen entry in the same form (`~/.killi`).
fn path_split(text: &str) -> (PathBuf, String, String) {
    if text == "~" {
        return (files::expand_home("~"), String::new(), "~".to_owned());
    }
    if let Some(at) = text.rfind('/') {
        let typed = &text[..at];
        let dir = if typed.is_empty() {
            if text.starts_with('/') {
                PathBuf::from("/")
            } else {
                files::expand_home("~")
            }
        } else {
            files::expand_home(typed)
        };
        (dir, text[at + 1..].to_owned(), typed.to_owned())
    } else {
        let dir = if text.starts_with('~') {
            files::expand_home("~")
        } else {
            PathBuf::from("/")
        };
        (dir, text.to_owned(), String::new())
    }
}

/// An entry of a folder being completed in path mode.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Listed {
    path: PathBuf,
    name: String,
    is_dir: bool,
}

/// What `dir` holds, read once per folder typed: each key in the same folder only matches
/// again. The kind comes with the entry (no `stat` each); only a link is followed, to show
/// a linked folder as one.
fn list_dir(dir: &Path) -> Vec<Listed> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => path.is_dir(),
                Ok(kind) => kind.is_dir(),
                Err(_) => false,
            };
            Listed { path, name, is_dir }
        })
        .collect()
}

/// Entries whose name matches `partial` fuzzily, best first (ties by name), each with the
/// matched chars; an empty partial lists the folder whole, by name.
fn match_entries<'a>(listed: &'a [Listed], partial: &str) -> Vec<(&'a Listed, Vec<usize>)> {
    let query = fuzzy::Query::new(partial);
    let mut found: Vec<(i64, &Listed, Vec<usize>)> = listed
        .iter()
        .filter_map(|entry| {
            query
                .score(&entry.name)
                .map(|(score, positions)| (score, entry, positions))
        })
        .collect();
    found.sort_by_cached_key(|(score, entry, _)| {
        (std::cmp::Reverse(*score), entry.name.to_lowercase())
    });
    found.truncate(PATH_LIMIT);
    found
        .into_iter()
        .map(|(_, entry, positions)| (entry, positions))
        .collect()
}

/// `12` or `12:5` as a line and column.
fn parse_line(text: &str) -> Option<(usize, Option<usize>)> {
    let mut parts = text.splitn(2, [':', ',']);
    let line = parts.next()?.trim().parse().ok()?;
    let column = parts.next().and_then(|column| column.trim().parse().ok());
    Some((line, column))
}

pub struct Picker {
    query: Entity<TextField>,
    files: Files,
    /// Project files that are recent too, by index, sorted: listed once, among the recent.
    duplicates: Vec<usize>,
    commands: Vec<(Command, SharedString)>,
    /// Lines in the active editor, for Go to Line's hint.
    lines: usize,
    /// Matches as indices into the recent files and then the project's, or into the
    /// commands, or (in path mode) into `path_entries`, with the matched chars.
    matches: Vec<(usize, Vec<usize>)>,
    /// The file a typed path names.
    found: Option<PathBuf>,
    /// Entries under the folder a typed path is in, as they are typed: the path,
    /// the matched chars in its name, the text completing it, and whether a folder.
    path_entries: Vec<(PathBuf, Vec<usize>, String, bool)>,
    /// The folder path mode last listed, and what it holds, kept while the typed path stays
    /// in it.
    folder_listing: Option<(PathBuf, Vec<Listed>)>,
    /// Bumped by each change of the query or the files; a file ranking started for an
    /// older one is dropped (and stops early), so the last query's results win.
    generation: Arc<AtomicU64>,
    /// The generation `matches` were made for.
    ranked: u64,
    /// The mode `matches` were made for: while files are ranked in the background the old
    /// matches stay shown, and indices into the commands mean nothing among the files.
    matched_mode: Mode,
    /// The selection was moved (an arrow key) since the matches were shown: Enter opens
    /// that row even while newer matches are being ranked.
    moved: bool,
    /// Files being ranked off the main thread.
    ranking: Option<Task<()>>,
    selected: usize,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PickerEvent> for Picker {}

impl Focusable for Picker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
}

impl Picker {
    /// A box starting with `prefix` typed (`>`, `:` or nothing).
    pub fn new(
        prefix: &str,
        files: Files,
        bound: &[(String, Command)],
        lines: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            let mut field = TextField::new("", window, cx)
                .with_placeholder("Search files by name or path, > for commands, : for a line");
            // Not typed: ⌘Z doesn't take the box's own prefix away.
            field.start_with(prefix, cx);
            field
        });
        let subscriptions = vec![cx.subscribe_in(&query, window, Self::query_event)];
        let commands = Command::all()
            .map(|command| {
                let keys = keymap::keys_for(bound, command)
                    .first()
                    .map(|keys| keymap::display(keys))
                    .unwrap_or_default();
                (command, keys.into())
            })
            .collect();
        let mut this = Self {
            query,
            duplicates: duplicates(&files),
            files,
            commands,
            lines,
            matches: Vec::new(),
            found: None,
            path_entries: Vec::new(),
            folder_listing: None,
            generation: Arc::new(AtomicU64::new(0)),
            ranked: 0,
            matched_mode: Mode::Files,
            moved: false,
            ranking: None,
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.update_matches(cx);
        this
    }

    fn query_event(
        &mut self,
        _: &Entity<TextField>,
        event: &FieldEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            FieldEvent::Changed(_) => self.update_matches(cx),
            FieldEvent::Confirmed(_) => self.confirm(cx),
            FieldEvent::Cancelled | FieldEvent::Blurred => cx.emit(PickerEvent::Dismissed),
        }
    }

    /// The folder has been listed, or listed again; the typed query stays.
    pub fn set_files(&mut self, files: Files, cx: &mut Context<Self>) {
        if files == self.files {
            return;
        }
        // The same files, only the listing done (or begun): the matches still hold, and
        // clearing them to rank again would blank a large folder's list for a moment.
        if (Arc::ptr_eq(&files.project, &self.files.project) || files.project == self.files.project)
            && files.recent == self.files.recent
        {
            self.files.listing = files.listing;
            self.files.folder = files.folder;
            cx.notify();
            return;
        }
        self.duplicates = duplicates(&files);
        self.files = files;
        // The matches index the old files; none are shown until the new ones are ranked.
        self.matches.clear();
        self.moved = false;
        self.update_matches(cx);
    }

    #[cfg(test)]
    pub(crate) fn files(&self) -> &Files {
        &self.files
    }

    /// Down one row, as the box's own key pressed again does.
    pub fn select_next(&mut self, cx: &mut Context<Self>) {
        self.step(1, cx);
    }

    /// Starts over as the box `prefix` opens (`>`, `:` or nothing).
    pub fn reset(&mut self, prefix: &str, cx: &mut Context<Self>) {
        self.query
            .update(cx, |field, cx| field.start_with(prefix, cx));
        // The folder may have changed since it was listed.
        self.folder_listing = None;
        self.update_matches(cx);
    }

    /// Whether the box is the one `prefix` opens.
    pub fn is_mode_of(&self, prefix: &str, cx: &App) -> bool {
        prefix_of(self.query.read(cx).text()) == prefix_of(prefix)
    }

    /// The file a match's index names: a recent one, or the project's.
    fn candidate(&self, index: usize) -> Option<&PathBuf> {
        let recent = self.files.recent.len();
        if index < recent {
            self.files.recent.get(index)
        } else {
            self.files.project.get(index - recent)
        }
    }

    fn update_matches(&mut self, cx: &mut Context<Self>) {
        let generation = self.generation.fetch_add(1, atomic::Ordering::Relaxed) + 1;
        // Whatever was being ranked is for an older query now, and a row picked among the
        // rows shown was picked for it too.
        self.ranking = None;
        self.moved = false;
        let text = self.query.read(cx).text().to_owned();
        let (mode, query) = mode_of(&text);
        let matches = match mode {
            Mode::Files => {
                let count = self.files.recent.len() + self.files.project.len();
                if query.is_empty() || count < BACKGROUND_FROM {
                    rank(
                        query,
                        &self.files.recent,
                        &self.files.project,
                        &self.duplicates,
                    )
                } else {
                    // The matches shown stay until the new ones are in, if they are files:
                    // a command's index would name some unrelated file.
                    if self.matched_mode != Mode::Files {
                        self.matches.clear();
                        self.selected = 0;
                        self.moved = false;
                        self.matched_mode = Mode::Files;
                    }
                    self.rank_in_background(query.to_owned(), generation, cx);
                    self.found = None;
                    self.path_entries.clear();
                    cx.notify();
                    return;
                }
            }
            Mode::Commands => {
                let prepared = fuzzy::Query::new(query);
                let scored = self
                    .commands
                    .iter()
                    .enumerate()
                    .filter_map(|(index, (command, _))| {
                        prepared
                            .score(command.title())
                            .map(|(score, positions)| (score, index, positions))
                    })
                    .collect();
                ordered(query, scored)
            }
            Mode::Path => {
                self.found = file_at(query);
                self.path_entries = if self.found.is_some() {
                    Vec::new()
                } else {
                    self.complete_path(query)
                };
                (0..self.path_entries.len())
                    .map(|index| (index, Vec::new()))
                    .collect()
            }
            Mode::Line => Vec::new(),
        };
        if mode != Mode::Path {
            self.found = None;
            self.path_entries.clear();
        }
        self.apply(generation, mode, matches, cx);
    }

    /// Scores the files against `query` off the main thread, the result applied only if
    /// nothing was typed meanwhile.
    fn rank_in_background(&mut self, query: String, generation: u64, cx: &mut Context<Self>) {
        let recent = self.files.recent.clone();
        let project = Arc::clone(&self.files.project);
        let duplicates = self.duplicates.clone();
        let current = Arc::clone(&self.generation);
        let ranked = cx.background_spawn(async move {
            rank_unless(&query, &recent, &project, &duplicates, &|| {
                current.load(atomic::Ordering::Relaxed) != generation
            })
        });
        self.ranking = Some(cx.spawn(async move |this, cx| {
            if let Some(matches) = ranked.await {
                let _ = this.update(cx, |this, cx| {
                    this.apply(generation, Mode::Files, matches, cx);
                });
            }
        }));
    }

    /// What the list says when it has no rows.
    fn no_rows(&self, mode: Mode, query: &str) -> &'static str {
        match mode {
            Mode::Path => "Nothing at this path",
            Mode::Files if !self.files.folder => {
                "Open a folder to search its files, or type a path like ~/.zshrc"
            }
            Mode::Files if self.files.listing && self.files.project.is_empty() => {
                "Listing the folder's files…"
            }
            Mode::Files if self.is_ranking() => "Searching…",
            Mode::Files if query.is_empty() => "No files in this folder",
            Mode::Files => "No matching files",
            Mode::Commands => "No matching commands",
            Mode::Line => "Type a line number",
        }
    }

    /// Whether the matches shown are for an older query, the new ones being ranked.
    fn is_ranking(&self) -> bool {
        self.ranked != self.generation.load(atomic::Ordering::Relaxed)
    }

    /// Shows `matches`, made for `generation` in `mode`, from the top; dropped if the query
    /// or the files changed since.
    fn apply(
        &mut self,
        generation: u64,
        mode: Mode,
        matches: Vec<(usize, Vec<usize>)>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation.load(atomic::Ordering::Relaxed) {
            return;
        }
        self.matches = matches;
        self.ranked = generation;
        self.matched_mode = mode;
        self.moved = false;
        self.selected = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    /// The entries completing a typed path, its folder read only when it changed.
    fn complete_path(&mut self, query: &str) -> Vec<(PathBuf, Vec<usize>, String, bool)> {
        let (dir, partial, typed) = path_split(query);
        if self
            .folder_listing
            .as_ref()
            .is_none_or(|(listed, _)| *listed != dir)
        {
            let entries = list_dir(&dir);
            self.folder_listing = Some((dir, entries));
        }
        let Some((_, listed)) = &self.folder_listing else {
            return Vec::new();
        };
        match_entries(listed, &partial)
            .into_iter()
            .map(|(entry, marks)| {
                let done = if entry.is_dir {
                    format!("{typed}/{}/", entry.name)
                } else {
                    format!("{typed}/{}", entry.name)
                };
                (entry.path.clone(), marks, done, entry.is_dir)
            })
            .collect()
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let count = self.matches.len().cast_signed();
        self.selected = (self.selected.cast_signed() + by)
            .rem_euclid(count)
            .unsigned_abs();
        self.moved = true;
        let strategy = if by > 0 {
            ScrollStrategy::Bottom
        } else {
            ScrollStrategy::Top
        };
        self.scroll.scroll_to_item(self.selected, strategy);
        cx.notify();
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let text = self.query.read(cx).text().to_owned();
        let (mode, query) = mode_of(&text);
        // Enter before the ranking is in: rank now, so it opens the best match for what was
        // typed, not for the query before; unless a row was picked among those shown.
        let picked = self.moved && self.selected < self.matches.len();
        if mode == Mode::Files && self.is_ranking() && !picked {
            // A new generation first, so the ranking under way stops early and can't land
            // after this one.
            let current = self.generation.fetch_add(1, atomic::Ordering::Relaxed) + 1;
            let matches = rank(
                query,
                &self.files.recent,
                &self.files.project,
                &self.duplicates,
            );
            self.ranking = None;
            self.apply(current, Mode::Files, matches, cx);
        }
        let chosen = match mode {
            // With no file open there is no line to go to.
            Mode::Line if self.lines == 0 => None,
            Mode::Line => {
                parse_line(query).map(|(line, column)| PickerEvent::GoToLine(line, column))
            }
            Mode::Files => self
                .matches
                .get(self.selected)
                .and_then(|(index, _)| self.candidate(*index))
                .map(|path| PickerEvent::Open(path.clone())),
            Mode::Path => {
                if let Some(found) = self.found.clone() {
                    Some(PickerEvent::Open(found))
                } else if let Some((path, _, done, is_dir)) = self
                    .matches
                    .get(self.selected)
                    .and_then(|(index, _)| self.path_entries.get(*index))
                    .cloned()
                {
                    if is_dir {
                        // A folder completes as typed, and the listing narrows to it; one
                        // undo goes back to what was typed.
                        let done = format!("{}{}", prefix_of(&text), done);
                        self.query
                            .update(cx, |field, cx| field.type_text(&done, cx));
                        None
                    } else {
                        Some(PickerEvent::Open(path))
                    }
                } else {
                    None
                }
            }
            Mode::Commands => self
                .matches
                .get(self.selected)
                .and_then(|(index, _)| self.commands.get(*index))
                .map(|(command, _)| PickerEvent::Run(*command)),
        };
        if let Some(chosen) = chosen {
            cx.emit(chosen);
        }
    }

    /// A row clicked: that row, the one seen, even while newer matches are being ranked.
    fn choose(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = index;
        self.moved = true;
        self.confirm(cx);
    }

    /// Each row: its title, its detail, and the matched chars in each. A file's
    /// detail is its folder as a path (`src/`, `~/code/`), so a query matching the
    /// folder shows there as well as in the name.
    fn rows(&self, mode: Mode) -> Vec<(SharedString, SharedString, Vec<usize>, Vec<usize>)> {
        if mode == Mode::Path {
            if let Some(path) = &self.found {
                let name = files::display_name(path);
                let folder = path.parent().map(files::abbreviate_home);
                return vec![(
                    name.into(),
                    folder.unwrap_or_default().into(),
                    Vec::new(),
                    Vec::new(),
                )];
            }
            return self
                .matches
                .iter()
                .map(|(index, _)| {
                    let (path, marks, _, is_dir) = &self.path_entries[*index];
                    let mut name = files::display_name(path);
                    if *is_dir {
                        name.push('/');
                    }
                    let folder = path
                        .parent()
                        .map(files::abbreviate_home)
                        .unwrap_or_default();
                    let folder = if folder.ends_with('/') {
                        folder
                    } else {
                        format!("{folder}/")
                    };
                    (name.into(), folder.into(), marks.clone(), Vec::new())
                })
                .collect();
        }
        self.matches
            .iter()
            .map(|(index, positions)| match mode {
                Mode::Files => {
                    let path = self
                        .candidate(*index)
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let (name, name_marks, folder, folder_marks) = split_path(&path, positions);
                    (name.into(), folder.into(), name_marks, folder_marks)
                }
                Mode::Commands | Mode::Line | Mode::Path => {
                    let (command, keys) = &self.commands[*index];
                    (
                        command.title().into(),
                        keys.clone(),
                        positions.clone(),
                        Vec::new(),
                    )
                }
            })
            .collect()
    }
}

/// A path split into its name and its folder, each with the matched char indices
/// into it: the folder as a path (`src/`, `~/code/`), so a query matching the
/// folder shows there too, not just in the name.
fn split_path(path: &str, positions: &[usize]) -> (String, Vec<usize>, String, Vec<usize>) {
    let split = path.rfind('/').map_or(0, |slash| slash + 1);
    let name_start = path[..split].chars().count();
    let name_marks = positions
        .iter()
        .filter_map(|at| at.checked_sub(name_start))
        .collect();
    let folder: Vec<char> = path[..split].chars().collect();
    // As `files::abbreviate_home` sees it: a home of `/` is no home to shorten.
    let home = files::home()
        .filter(|home| home != Path::new("/"))
        .map(|home| home.to_string_lossy().into_owned())
        .unwrap_or_default();
    let home_len = home.chars().count();
    let under_home = !home.is_empty()
        && home_len <= folder.len()
        && folder[..home_len] == home.chars().collect::<Vec<_>>()
        && (folder.len() == home_len || folder[home_len] == '/');
    let (hint, home_len) = if under_home {
        let mut hint = String::from("~");
        hint.extend(&folder[home_len..]);
        (hint, Some(home_len))
    } else {
        (folder.into_iter().collect(), None)
    };
    let folder_marks = positions
        .iter()
        .filter_map(|&at| {
            if at >= name_start {
                return None;
            }
            // `~` stands for the home prefix; chars inside it carry no mark.
            home_len.map_or(Some(at), |home| at.checked_sub(home).map(|at| at + 1))
        })
        .collect();
    (path[split..].to_owned(), name_marks, hint, folder_marks)
}

/// Project files that are among the recent, by index, sorted.
fn duplicates(files: &Files) -> Vec<usize> {
    let mut found: Vec<usize> = files
        .recent
        .iter()
        .filter_map(|path| files.project.binary_search(path).ok())
        .collect();
    found.sort_unstable();
    found
}

/// The recent files and the project's scored against `query`, best first: with nothing
/// typed, the recent ones, latest first, then the project's in order. Indices count the
/// recent files first, then the project's, whose `duplicates` (sorted) are left out.
fn rank(
    query: &str,
    recent: &[PathBuf],
    project: &[PathBuf],
    duplicates: &[usize],
) -> Vec<(usize, Vec<usize>)> {
    rank_unless(query, recent, project, duplicates, &|| false).unwrap_or_default()
}

/// As [`rank`], giving up (`None`) as soon as `stale` says the query has changed.
fn rank_unless(
    query: &str,
    recent: &[PathBuf],
    project: &[PathBuf],
    duplicates: &[usize],
    stale: &dyn Fn() -> bool,
) -> Option<Vec<(usize, Vec<usize>)>> {
    let from = recent.len();
    let candidates = recent
        .iter()
        .enumerate()
        .map(|(index, path)| (index, path, RECENT_BONUS))
        .chain(
            project
                .iter()
                .enumerate()
                .filter(|(index, _)| duplicates.binary_search(index).is_err())
                .map(|(index, path)| (from + index, path, 0)),
        );
    let prepared = fuzzy::Query::new(query);
    if prepared.is_empty() {
        // Everything matches alike: the first ones, in order.
        return Some(
            candidates
                .take(SHOWN_LIMIT)
                .map(|(index, _, _)| (index, Vec::new()))
                .collect(),
        );
    }
    let mut scored = Vec::new();
    for (count, (index, path, bonus)) in candidates.enumerate() {
        if count % CANCEL_EVERY == 0 && stale() {
            return None;
        }
        if let Some((score, positions)) = prepared.score(&path.to_string_lossy()) {
            scored.push((score + bonus, index, positions));
        }
    }
    Some(ordered(query, scored))
}

/// Matches best first, ties in their order; with nothing typed, all in their order. Only
/// the shown are sorted: the rest are cut off unsorted first.
fn ordered(query: &str, mut scored: Vec<(i64, usize, Vec<usize>)>) -> Vec<(usize, Vec<usize>)> {
    if !query.is_empty() {
        let best_first = |a: &(i64, usize, Vec<usize>), b: &(i64, usize, Vec<usize>)| -> Ordering {
            b.0.cmp(&a.0).then(a.1.cmp(&b.1))
        };
        if scored.len() > SHOWN_LIMIT {
            scored.select_nth_unstable_by(SHOWN_LIMIT - 1, best_first);
            scored.truncate(SHOWN_LIMIT);
        }
        // Indices are unique, so the unstable sort is still deterministic.
        scored.sort_unstable_by(best_first);
    }
    scored.truncate(SHOWN_LIMIT);
    scored
        .into_iter()
        .map(|(_, index, positions)| (index, positions))
        .collect()
}

impl Render for Picker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.global::<Theme>();
        let text = self.query.read(cx).text().to_owned();
        let (mode, query) = mode_of(&text);
        let rows = self.rows(mode);
        let list: AnyElement = if mode == Mode::Line {
            let hint = match parse_line(query) {
                _ if self.lines == 0 => "Open a file to go to a line".to_owned(),
                Some((line, Some(column))) => format!("Go to line {line}, column {column}"),
                Some((line, None)) => format!("Go to line {line}"),
                None => format!("Type a line number between 1 and {}", self.lines),
            };
            div()
                .px_3()
                .py_2()
                .text_color(theme.muted)
                .child(hint)
                .into_any_element()
        } else if rows.is_empty() {
            div()
                .px_3()
                .py_2()
                .text_color(theme.muted)
                .child(self.no_rows(mode, query))
                .into_any_element()
        } else {
            let selected = self.selected;
            let count = rows.len();
            let picker = cx.entity();
            #[expect(clippy::cast_precision_loss, reason = "a dozen rows")]
            let height = px(ROW_HEIGHT * count.min(ROWS) as f32);
            uniform_list("picker-rows", count, move |range, _, _| {
                range
                    .map(|index| {
                        row_element(
                            index,
                            &rows[index],
                            index == selected,
                            &theme,
                            picker.clone(),
                        )
                    })
                    .collect()
            })
            .track_scroll(self.scroll.clone())
            .h(height)
            .px_2()
            .into_any_element()
        };
        div()
            .id("picker")
            .key_context("Picker")
            .occlude()
            .w(px(580.))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme.divider)
            .bg(theme.popover_bg)
            .shadow_lg()
            .text_size(px(13.))
            .text_color(theme.chrome_text)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(-1, cx)))
            .child(
                div().p_2().child(
                    div()
                        .h(px(28.))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.accent)
                        .bg(theme.editor_bg)
                        .child(self.query.clone()),
                ),
            )
            .child(div().pb_1().child(list))
    }
}

/// One list row, opening itself when clicked.
fn row_element(
    index: usize,
    data: &(SharedString, SharedString, Vec<usize>, Vec<usize>),
    selected: bool,
    theme: &Theme,
    picker: Entity<Picker>,
) -> gpui::Stateful<gpui::Div> {
    let (title, detail, positions, detail_positions) = data.clone();
    row(
        index,
        &title,
        &positions,
        &detail,
        &detail_positions,
        selected,
        theme,
    )
    .on_click(move |_: &ClickEvent, _, cx| {
        picker.update(cx, |picker, cx| picker.choose(index, cx));
    })
}

fn row(
    index: usize,
    title: &str,
    positions: &[usize],
    detail: &str,
    detail_positions: &[usize],
    selected: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    // The best match, the selected row, carries its folder in full; the rest are dimmed.
    let detail_base = if selected {
        theme.chrome_text
    } else {
        theme.muted
    };
    div()
        .id(index)
        .w_full()
        .h(px(ROW_HEIGHT))
        .px_2()
        .flex()
        .items_center()
        .gap_3()
        .rounded_md()
        .cursor_pointer()
        .when(selected, |row| row.bg(theme.selected))
        .child(div().flex().flex_none().children(marked(
            title,
            positions,
            theme.chrome_text,
            theme,
        )))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .overflow_hidden()
                .text_size(px(12.))
                .children(marked(detail, detail_positions, detail_base, theme)),
        )
}

/// A text split into runs at the matched chars, the matched in the accent color.
fn marked(text: &str, positions: &[usize], base: Hsla, theme: &Theme) -> Vec<AnyElement> {
    let mut pieces: Vec<AnyElement> = Vec::new();
    let mut run = String::new();
    let mut run_matched = false;
    for (at, ch) in text.chars().enumerate() {
        let matched = positions.contains(&at);
        if matched != run_matched && !run.is_empty() {
            pieces.push(piece(std::mem::take(&mut run), run_matched, base, theme));
        }
        run_matched = matched;
        run.push(ch);
    }
    if !run.is_empty() {
        pieces.push(piece(run, run_matched, base, theme));
    }
    pieces
}

fn piece(text: String, matched: bool, base: Hsla, theme: &Theme) -> AnyElement {
    div()
        .text_color(if matched { theme.accent } else { base })
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{TestAppContext, VisualTestContext};

    use super::*;

    fn path_entries(dir: &Path, partial: &str) -> Vec<(PathBuf, Vec<usize>)> {
        match_entries(&list_dir(dir), partial)
            .into_iter()
            .map(|(entry, marks)| (entry.path.clone(), marks))
            .collect()
    }

    /// A box opened with `prefix` over `project`, a file of `lines` lines in front (none
    /// with 0), and the events it sends.
    fn picker<'a>(
        prefix: &str,
        project: Vec<PathBuf>,
        lines: usize,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Picker>,
        Rc<RefCell<Vec<PickerEvent>>>,
        &'a mut VisualTestContext,
    ) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let files = Files {
            project: Arc::new(project),
            recent: Vec::new(),
            listing: false,
            folder: true,
        };
        let prefix = prefix.to_owned();
        let (picker, cx) =
            cx.add_window_view(|window, cx| Picker::new(&prefix, files, &[], lines, window, cx));
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&events);
        cx.update(|_, cx| {
            cx.subscribe(&picker, move |_, event: &PickerEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
        });
        cx.run_until_parked();
        (picker, events, cx)
    }

    fn type_query(picker: &Entity<Picker>, text: &str, cx: &mut VisualTestContext) {
        picker.update(cx, |picker, cx| {
            picker
                .query
                .update(cx, |field, cx| field.type_text(text, cx));
        });
    }

    #[gpui::test]
    fn the_last_query_should_win(cx: &mut TestAppContext) {
        // Enough files to be ranked off the main thread.
        let project: Vec<PathBuf> = (0..BACKGROUND_FROM)
            .map(|at| {
                PathBuf::from(format!(
                    "src/{}{at}.rs",
                    if at % 2 == 0 { "alpha" } else { "beta" }
                ))
            })
            .collect();
        let (picker, events, cx) = picker("", project.clone(), 1, cx);
        // Two keys before either ranking is in: only the second's results show.
        type_query(&picker, "alpha", cx);
        type_query(&picker, "beta", cx);
        cx.run_until_parked();
        let expected = rank("beta", &[], &project, &[]);
        let (matches, generation) = picker.read_with(cx, |picker, _| {
            (
                picker.matches.clone(),
                picker.generation.load(atomic::Ordering::Relaxed),
            )
        });
        assert_eq!(matches, expected);
        assert_ne!(matches.len(), 0);
        // A ranking finishing late, for an older query, is dropped.
        picker.update(cx, |picker, cx| {
            picker.apply(generation - 1, Mode::Files, vec![(0, Vec::new())], cx);
        });
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.matches.clone()),
            expected
        );
        // Enter before the ranking is in opens the best match for what was typed.
        type_query(&picker, "alpha42.rs", cx);
        picker.update(cx, Picker::confirm);
        assert_eq!(
            events.borrow().as_slice(),
            [PickerEvent::Open(PathBuf::from("src/alpha42.rs"))]
        );
    }

    #[gpui::test]
    fn the_palette_should_show_each_commands_keys(cx: &mut TestAppContext) {
        // DESIGN A9: the palette is where a command's keys are learned.
        cx.update(|cx| cx.set_global(Theme::default()));
        let (bound, _) = keymap::resolve(None);
        let files = Files {
            project: Arc::new(Vec::new()),
            recent: Vec::new(),
            listing: false,
            folder: true,
        };
        let (picker, cx) =
            cx.add_window_view(|window, cx| Picker::new(">", files, &bound, 0, window, cx));
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            let keys = |wanted: Command| {
                picker
                    .commands
                    .iter()
                    .find(|(command, _)| *command == wanted)
                    .map(|(_, keys)| keys.to_string())
            };
            assert_eq!(
                keys(Command::ToggleLineComment),
                Some(keymap::display("cmd-/"))
            );
            assert_eq!(keys(Command::GoToLine), Some(keymap::display("ctrl-g")));
        });
    }

    #[gpui::test]
    fn go_to_line_should_do_nothing_with_no_file_open(cx: &mut TestAppContext) {
        let (picker, events, cx) = picker(":", Vec::new(), 0, cx);
        type_query(&picker, ":12", cx);
        picker.update(cx, Picker::confirm);
        assert!(events.borrow().is_empty());
    }

    #[gpui::test]
    fn path_mode_should_read_a_folder_once_while_typing_in_it(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiled-path-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("one.txt"), "").unwrap();
        let typed = dir.to_string_lossy().into_owned();
        let (picker, _, cx) = picker("", Vec::new(), 1, cx);
        let names = |picker: &Entity<Picker>, cx: &mut VisualTestContext| -> Vec<String> {
            picker.read_with(cx, |picker, _| {
                picker
                    .path_entries
                    .iter()
                    .map(|(_, _, done, _)| {
                        done.rsplit('/')
                            .find(|part| !part.is_empty())
                            .unwrap_or_default()
                            .to_owned()
                    })
                    .collect()
            })
        };
        type_query(&picker, &format!("{typed}/"), cx);
        let first = names(&picker, cx);
        // A file made meanwhile shows only once the folder is typed anew.
        std::fs::write(dir.join("two.txt"), "").unwrap();
        type_query(&picker, &format!("{typed}/txt"), cx);
        let same_folder = names(&picker, cx);
        type_query(&picker, &format!("{typed}/sub/"), cx);
        type_query(&picker, &format!("{typed}/txt"), cx);
        let read_again = names(&picker, cx);
        let kinds = picker.read_with(cx, |picker, _| {
            picker
                .path_entries
                .iter()
                .map(|(_, _, _, is_dir)| *is_dir)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            (first, same_folder, read_again, kinds),
            (
                vec!["one.txt".to_owned(), "sub".to_owned()],
                vec!["one.txt".to_owned()],
                vec!["one.txt".to_owned(), "two.txt".to_owned()],
                vec![false, false]
            )
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The box's text after the Edit menu's Undo, sent to the focused query.
    fn undone(picker: &Entity<Picker>, cx: &mut VisualTestContext) -> String {
        let focus = picker.read_with(cx, Focusable::focus_handle);
        cx.update(|window, _| window.focus(&focus));
        cx.run_until_parked();
        cx.dispatch_action(crate::editor::Undo);
        picker.read_with(cx, |picker, cx| picker.query.read(cx).text().to_owned())
    }

    #[gpui::test]
    fn undo_should_keep_the_prefix_the_box_opened_with(cx: &mut TestAppContext) {
        let (picker, _, cx) = picker(">", Vec::new(), 1, cx);
        assert_eq!(undone(&picker, cx), ">");
        picker.update(cx, |picker, cx| picker.reset(":", cx));
        assert_eq!(undone(&picker, cx), ":");
    }

    #[gpui::test]
    fn undo_should_take_a_folder_completion_back_to_what_was_typed(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiled-complete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let typed = format!("{}/s", dir.to_string_lossy());
        let (picker, _, cx) = picker("", Vec::new(), 1, cx);
        type_query(&picker, &typed, cx);
        picker.update(cx, Picker::confirm);
        let completed = picker.read_with(cx, |picker, cx| picker.query.read(cx).text().to_owned());
        assert!(completed.ends_with("/sub/"), "{completed}");
        assert_eq!(undone(&picker, cx), typed);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_the_shown_matches_should_need_sorting() {
        // More matches than shown, scores repeating: the cut keeps the best, in order,
        // ties by index, as a full sort would.
        let scored: Vec<(i64, usize, Vec<usize>)> = (0..1_000)
            .map(|index| (i64::try_from(index * 7 % 13).unwrap(), index, Vec::new()))
            .collect();
        let mut sorted = scored.clone();
        sorted.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let expected: Vec<usize> = sorted
            .iter()
            .take(SHOWN_LIMIT)
            .map(|(_, index, _)| *index)
            .collect();
        let got: Vec<usize> = ordered("q", scored)
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn recent_files_should_come_first_and_only_once() {
        let recent = [PathBuf::from("src/b.rs"), PathBuf::from("/tmp/notes.txt")];
        let project = [
            PathBuf::from("a.rs"),
            PathBuf::from("src/b.rs"),
            PathBuf::from("src/c.rs"),
        ];
        let files = Files {
            project: Arc::new(project.to_vec()),
            recent: recent.to_vec(),
            listing: false,
            folder: true,
        };
        let duplicates = duplicates(&files);
        let indices = |query: &str| -> Vec<usize> {
            rank(query, &recent, &project, &duplicates)
                .into_iter()
                .map(|(index, _)| index)
                .collect()
        };
        // Nothing typed: the recent files, then the rest in order, `src/b.rs` once. A
        // recent file wins a tie ("rs"), not a clearly better match ("c.rs").
        assert_eq!(
            (
                duplicates.clone(),
                indices(""),
                indices("rs"),
                indices("c.rs")
            ),
            (vec![1], vec![0, 1, 2, 4], vec![0, 2, 4], vec![4, 0])
        );
    }

    #[test]
    fn the_prefix_should_pick_the_mode() {
        assert_eq!(
            [mode_of("main"), mode_of("> save"), mode_of(":12")],
            [
                (Mode::Files, "main"),
                (Mode::Commands, "save"),
                (Mode::Line, "12")
            ]
        );
    }

    #[test]
    fn a_path_should_be_one_with_or_without_the_command_prefix() {
        assert_eq!(
            [
                mode_of("~/.npmrc"),
                mode_of("/etc/hosts "),
                mode_of("> ~/.npmrc"),
                mode_of(":~")
            ],
            [
                (Mode::Path, "~/.npmrc"),
                (Mode::Path, "/etc/hosts"),
                (Mode::Path, "~/.npmrc"),
                (Mode::Line, "~")
            ]
        );
    }

    #[test]
    fn a_path_should_name_a_file_or_nothing() {
        let dir = std::env::temp_dir().join(format!("kiled-picker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "hello\n").unwrap();
        let file = dir.join("notes.txt").canonicalize().unwrap();
        let typed = |path: PathBuf| path.to_string_lossy().into_owned();
        assert_eq!(
            [
                file_at(&typed(dir.join("notes.txt"))),
                file_at(&typed(dir.join("missing.txt"))),
                file_at(&typed(dir.clone())),
                file_at("~nobody/notes.txt"),
            ],
            [Some(file), None, None, None]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_line_may_carry_a_column() {
        assert_eq!(
            [parse_line("12"), parse_line("12:5"), parse_line("x")],
            [Some((12, None)), Some((12, Some(5))), None]
        );
    }

    #[test]
    fn a_path_should_split_its_name_and_folder_marks() {
        // `srcpick` against `crates/kiled/src/picker.rs`: `src` in the folder, `pick`
        // in the name, each marked where it matched.
        let (name, name_marks, folder, folder_marks) =
            split_path("crates/kiled/src/picker.rs", &[13, 14, 15, 17, 18, 19, 20]);
        assert_eq!(
            (name, name_marks, folder, folder_marks),
            (
                "picker.rs".to_owned(),
                vec![0, 1, 2, 3],
                "crates/kiled/src/".to_owned(),
                vec![13, 14, 15]
            )
        );
    }

    #[test]
    fn a_typed_path_should_split_into_folder_and_name() {
        let home = files::expand_home("~");
        assert_eq!(
            [
                path_split("~/.ki"),
                path_split("/etc/ho"),
                path_split("~/.killi/"),
                path_split("/"),
            ],
            [
                (home.clone(), ".ki".to_owned(), "~".to_owned()),
                (PathBuf::from("/etc"), "ho".to_owned(), "/etc".to_owned()),
                (home.join(".killi"), String::new(), "~/.killi".to_owned()),
                (PathBuf::from("/"), String::new(), String::new()),
            ]
        );
    }

    #[test]
    fn path_entries_should_list_what_matches() {
        let dir = std::env::temp_dir().join(format!("kiled-path-entries-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".killi")).unwrap();
        std::fs::write(dir.join(".killi/config.toml"), "").unwrap();
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        std::fs::write(dir.join("notes.txt"), "").unwrap();
        std::fs::write(dir.join("proj/main.rs"), "").unwrap();
        std::fs::write(dir.join("proj/machine.rs"), "").unwrap();
        std::fs::write(dir.join(".hidden"), "").unwrap();
        let names = |dir: &Path, partial: &str| -> Vec<String> {
            path_entries(dir, partial)
                .into_iter()
                .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let entries = path_entries(&dir, ".ki");
        assert_eq!(
            [
                names(&dir, ".ki"),
                names(&dir, ""),
                names(&dir, "NOT"),
                names(&dir, "zzz"),
                names(&dir.join(".killi"), "con"),
                names(&dir, "kli"),
                names(&dir, "nt"),
                names(&dir.join("proj"), "mn"),
            ],
            [
                vec![".killi".to_owned()],
                vec![
                    ".hidden".to_owned(),
                    ".killi".to_owned(),
                    "notes.txt".to_owned(),
                    "proj".to_owned()
                ],
                vec!["notes.txt".to_owned()],
                Vec::new(),
                vec!["config.toml".to_owned()],
                vec![".killi".to_owned()],
                vec!["notes.txt".to_owned()],
                vec!["main.rs".to_owned(), "machine.rs".to_owned()],
            ]
        );
        assert_eq!(
            entries.first().map(|(_, marks)| marks.clone()),
            Some(vec![0, 1, 2])
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_home_path_should_show_tilde_and_keep_its_marks() {
        let home = std::env::var("HOME").unwrap();
        let at = home.chars().count();
        let path = format!("{home}/code/main.rs");
        // `codem`: `code` in the folder, `m` in the name.
        let (name, name_marks, folder, folder_marks) =
            split_path(&path, &[at + 1, at + 2, at + 3, at + 4, at + 6]);
        assert_eq!(
            (name, name_marks, folder, folder_marks),
            (
                "main.rs".to_owned(),
                vec![0],
                "~/code/".to_owned(),
                vec![2, 3, 4, 5]
            )
        );
    }

    /// Enough files to be ranked off the main thread, half `alpha`, half `beta`.
    fn many_files() -> Vec<PathBuf> {
        (0..BACKGROUND_FROM)
            .map(|at| {
                PathBuf::from(format!(
                    "src/{}{at}.rs",
                    if at % 2 == 0 { "alpha" } else { "beta" }
                ))
            })
            .collect()
    }

    #[gpui::test]
    fn a_row_picked_while_ranking_should_open_that_row(cx: &mut TestAppContext) {
        let (picker, events, cx) = picker("", many_files(), 1, cx);
        type_query(&picker, "alpha", cx);
        cx.run_until_parked();
        // Typed on, the ranking not in yet: the rows shown are still `alpha`'s.
        type_query(&picker, "4", cx);
        let shown: Vec<PathBuf> = picker.read_with(cx, |picker, _| {
            picker
                .matches
                .iter()
                .take(3)
                .filter_map(|(index, _)| picker.candidate(*index).cloned())
                .collect()
        });
        picker.update(cx, |picker, cx| picker.choose(2, cx));
        // An arrow, then Enter: the row moved to.
        type_query(&picker, "2", cx);
        let moved_to: Vec<PathBuf> = picker.update(cx, |picker, cx| {
            picker.step(1, cx);
            picker
                .matches
                .get(picker.selected)
                .and_then(|(index, _)| picker.candidate(*index).cloned())
                .into_iter()
                .collect()
        });
        picker.update(cx, Picker::confirm);
        assert_eq!(
            events.borrow().as_slice(),
            [
                PickerEvent::Open(shown[2].clone()),
                PickerEvent::Open(moved_to[0].clone())
            ]
        );
    }

    #[gpui::test]
    fn commands_shown_should_not_stand_for_files_while_ranking(cx: &mut TestAppContext) {
        let (picker, events, cx) = picker(">", many_files(), 1, cx);
        let commands = picker.read_with(cx, |picker, _| picker.matches.len());
        // From the commands to the files: a ranking starts, and the commands' rows go.
        picker.update(cx, |picker, cx| {
            picker.query.update(cx, |field, cx| field.set_text("", cx));
            picker
                .query
                .update(cx, |field, cx| field.type_text("alpha", cx));
        });
        let (stale, rows) = picker.update(cx, |picker, _| {
            (picker.matches.len(), picker.rows(Mode::Files))
        });
        picker.update(cx, |picker, cx| {
            picker.step(1, cx);
            picker.confirm(cx);
        });
        assert!(commands > 0);
        assert_eq!((stale, rows.len()), (0, 0));
        // Nothing was picked among stale rows: Enter ranks and opens the best match.
        assert!(matches!(
            events.borrow().as_slice(),
            [PickerEvent::Open(path)] if path.to_string_lossy().contains("alpha")
        ));
    }

    #[gpui::test]
    fn enter_while_ranking_should_outlast_the_ranking(cx: &mut TestAppContext) {
        let (picker, _, cx) = picker("", many_files(), 1, cx);
        type_query(&picker, "beta", cx);
        let before = picker.read_with(cx, |picker, _| {
            picker.generation.load(atomic::Ordering::Relaxed)
        });
        picker.update(cx, Picker::confirm);
        let after = picker.read_with(cx, |picker, _| {
            picker.generation.load(atomic::Ordering::Relaxed)
        });
        // The ranking under way was for `before`: it gives up rather than land later.
        assert!(after > before);
    }

    #[gpui::test]
    fn the_listing_ending_should_keep_the_rows(cx: &mut TestAppContext) {
        let (picker, _, cx) = picker("", many_files(), 1, cx);
        type_query(&picker, "alpha", cx);
        cx.run_until_parked();
        let (before, mut files) = picker.read_with(cx, |picker, _| {
            (picker.matches.clone(), picker.files.clone())
        });
        files.listing = !files.listing;
        picker.update(cx, |picker, cx| picker.set_files(files, cx));
        // At once, without waiting for a ranking.
        let (after, listing) = picker.read_with(cx, |picker, _| {
            (picker.matches.clone(), picker.files.listing)
        });
        assert_ne!(before.len(), 0);
        assert_eq!((after, listing), (before, true));
    }
}
