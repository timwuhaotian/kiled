//! A document in a tab: its text and cursors, how it scrolls, and what keys, the mouse, the
//! IME and the language server do to it (DESIGN.md §4, §6).
//!
//! The editing itself is `kiled_core`'s; this view routes input to it, keeps the language
//! server in step after every edit, and draws through [`EditorElement`].

use std::{
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase, Entity, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, KeyBinding, KeyContext, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollDelta, ScrollWheelEvent, SharedString,
    Stateful, Subscription, Task, UTF16Selection, Window, actions, canvas, div, point, prelude::*,
    px,
};
use kiled_core::{
    document::{AnchorId, Diagnostic, Document, Position},
    files::{self, DiskState, Stamp},
    language::{self, Language},
    lsp::protocol,
    movement, ops,
    selection::{Selection, Selections},
    text,
};

use crate::{
    completion::{CompletionMenu, Hover},
    editor_element::{EditorElement, f, whole},
    find::FindBar,
    lsp::{Lsp, ServerId},
    settings::Settings,
};

actions!(
    editor,
    [
        Undo,
        Redo,
        Cut,
        Copy,
        Paste,
        Find,
        Replace,
        FindNext,
        FindPrevious,
        ToggleLineComment,
        Indent,
        Outdent,
        MoveLineUp,
        MoveLineDown,
        CopyLineUp,
        CopyLineDown,
        DeleteLine,
        InsertLineBelow,
        InsertLineAbove,
        Newline,
        Tab,
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToLineStart,
        DeleteToLineEnd,
        SelectAll,
        ExpandLineSelection,
        AddNextOccurrence,
        SelectAllOccurrences,
        AddCursorAbove,
        AddCursorBelow,
        Cancel,
        MoveLeft,
        MoveRight,
        MoveUp,
        MoveDown,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        MoveWordLeft,
        MoveWordRight,
        SelectWordLeft,
        SelectWordRight,
        MoveToLineStart,
        MoveToLineEnd,
        SelectToLineStart,
        SelectToLineEnd,
        MoveToLineBeginning,
        SelectToLineBeginning,
        MoveToStart,
        MoveToEnd,
        SelectToStart,
        SelectToEnd,
        PageUp,
        PageDown,
        SelectPageUp,
        SelectPageDown,
        GoToDefinition,
        NextProblem,
        PreviousProblem,
        TriggerSuggest,
        ShowHover,
        FormatDocument,
    ]
);

actions!(
    completion,
    [
        CompletionNext,
        CompletionPrevious,
        CompletionNextPage,
        CompletionPreviousPage,
        CompletionAccept,
        CompletionDismiss,
    ]
);

/// The completion menu's keys; fixed, and live only while it is open.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("Editor && completing");
    vec![
        KeyBinding::new("down", CompletionNext, cx),
        KeyBinding::new("ctrl-n", CompletionNext, cx),
        KeyBinding::new("up", CompletionPrevious, cx),
        KeyBinding::new("ctrl-p", CompletionPrevious, cx),
        KeyBinding::new("pagedown", CompletionNextPage, cx),
        KeyBinding::new("pageup", CompletionPreviousPage, cx),
        KeyBinding::new("enter", CompletionAccept, cx),
        KeyBinding::new("tab", CompletionAccept, cx),
        KeyBinding::new("escape", CompletionDismiss, cx),
    ]
}

/// The cursor blinks this often while the window is active and nothing is typed.
pub const BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// How often a drag held above or below the editor scrolls it: once a frame.
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(16);

/// What an editor was when a background read of its file began, for
/// [`Editor::apply_reload`] to tell whether that read is still wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReloadToken {
    stamp: Option<Stamp>,
    revision: u64,
}

/// A look at an editor's file on disk, taken from [`Editor::disk_check`] to run off the
/// main thread.
#[derive(Clone, Debug)]
pub struct DiskCheck {
    path: PathBuf,
    stamp: Option<Stamp>,
    token: ReloadToken,
    read: bool,
}

impl DiskCheck {
    /// Stats the file (reading it when only its ctime moved) and, if it changed and the
    /// editor had no unsaved edits, reads it. Blocking: for a background thread.
    #[must_use]
    pub fn run(self) -> DiskReport {
        let state = match files::disk_state(&self.path, &self.stamp) {
            // Never read or written: nothing to compare with.
            DiskState::Changed if self.stamp.is_none() => DiskState::Unchanged,
            state => state,
        };
        let loaded = (state == DiskState::Changed && self.read)
            .then(|| files::load_file(&self.path).map_err(|err| err.to_string()));
        DiskReport {
            path: self.path,
            token: self.token,
            state,
            loaded,
        }
    }
}

/// What a [`DiskCheck`] found, for [`Editor::apply_disk_check`].
#[derive(Debug)]
pub struct DiskReport {
    path: PathBuf,
    token: ReloadToken,
    state: DiskState,
    /// The new contents, when the file changed and was read.
    loaded: Option<Result<files::Loaded, String>>,
}

/// What [`Editor::apply_disk_check`] did, for the workspace to tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiskOutcome {
    /// Nothing changed on disk.
    Unchanged,
    /// The editor changed while the check ran (saved, reloaded, moved): nothing was done.
    Stale,
    /// The file is gone; `newly` the first time this was found.
    Deleted { newly: bool },
    /// The file changed and its new contents were taken.
    Reloaded,
    /// The file changed but couldn't be read: why, to tell.
    Failed(String),
    /// The file changed under unsaved edits; `newly` the first time this was found.
    Conflict { newly: bool },
}

/// What an editor tells its workspace.
#[derive(Clone, Debug, PartialEq)]
pub enum EditorEvent {
    /// Its title or dirty state changed: the tab and window title follow.
    TitleChanged,
    /// Its text or cursors changed: worth saving the session for.
    Changed,
    /// Go to Definition found a place in another file.
    OpenLocation {
        /// The file.
        path: PathBuf,
        /// Where in it.
        start: Position,
        /// And to where.
        end: Position,
    },
    /// The cursor jumped from `offset` (a definition, a problem): Back returns there.
    Jumped(usize),
    /// The user right-clicked the editor; the workspace shows its menu at `position`.
    ContextMenu { position: Point<Pixels> },
    /// A composition that put off taking a change on disk ended: the file wants looking
    /// at again.
    DiskCheckOwed,
}

/// Where the next frame scrolls to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reveal {
    /// The newest cursor, with as little scrolling as will do.
    Newest,
    /// `offset`, in the middle of the view unless it is already in view.
    Center(usize),
}

/// How a mouse drag extends the selection it started.
#[derive(Clone, Debug)]
enum DragMode {
    Char,
    Word(Range<usize>),
    Line(Range<usize>),
}

#[derive(Clone, Debug)]
struct Drag {
    anchor: usize,
    mode: DragMode,
    /// Alt-click adds a cursor; the drag then shapes that new selection, not all of them.
    adding: bool,
}

/// Where the editor was last drawn, for the mouse, the IME and the popovers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    /// The editor's whole area.
    pub bounds: Bounds<Pixels>,
    /// Where column 0 is drawn, before scrolling.
    pub text_left: Pixels,
    pub line_height: Pixels,
    pub cell_width: Pixels,
    /// Lines that fit in the view.
    pub visible_lines: usize,
    /// The scrollbar's track, when the text is taller than the view.
    pub scrollbar: Option<Bounds<Pixels>>,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags of the view, not a state machine"
)]
pub struct Editor {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) doc: Document,
    path: Option<PathBuf>,
    /// The file as last read or written, to notice changes made elsewhere.
    stamp: Option<Stamp>,
    /// Where the path led through its symlinks when last read or written: a save refuses
    /// to write elsewhere if a link was changed meanwhile.
    target: Option<PathBuf>,
    /// The file was deleted or moved away on disk: the tab counts as unsaved, so closing
    /// it asks first, and saving writes it again.
    deleted: bool,
    /// The mixed-line-endings notice was handed out ([`Self::open_notice`]).
    notice_shown: bool,
    /// The title and dirty state last told with [`EditorEvent::TitleChanged`].
    shown_title: Option<(SharedString, bool)>,
    /// "Untitled-N" while it has no path.
    untitled: u32,
    pub(crate) lsp: Entity<Lsp>,
    pub(crate) server: Option<ServerId>,
    pub(crate) lsp_version: i64,
    /// First line in view, fractional while scrolling smoothly.
    pub(crate) scroll_top: f32,
    pub(crate) scroll_left: Pixels,
    pub(crate) reveal: Option<Reveal>,
    pub(crate) geometry: Option<Geometry>,
    pub(crate) cursor_visible: bool,
    last_input: Instant,
    drag: Option<Drag>,
    /// The pointer's offset from the scrollbar thumb's top while dragging it.
    scrollbar_drag: Option<Pixels>,
    /// Where the pointer last was during a text drag, for the autoscroll to go on from.
    drag_position: Option<Point<Pixels>>,
    /// Scrolls while a text drag is held above or below the editor.
    autoscroll: Option<Task<()>>,
    /// Cmd-D started from a bare cursor, so it matches whole words.
    whole_word_search: bool,
    pub(crate) find: Option<FindBar>,
    pub(crate) completion: Option<CompletionMenu>,
    pub(crate) completion_task: Option<Task<()>>,
    pub(crate) hover: Option<Hover>,
    pub(crate) hover_task: Option<Task<()>>,
    pub(crate) pull_task: Option<Task<()>>,
    /// A short message in the status bar ("No definition found").
    pub(crate) message: Option<SharedString>,
    /// The file changed on disk while this had unsaved edits, and the user was told.
    pub(crate) conflict: bool,
    /// A disk check found the file changed while a composition was under way, and took
    /// nothing: its preedit isn't text to keep or to replace. When the composition ends,
    /// [`EditorEvent::DiskCheckOwed`] asks for another.
    disk_check_owed: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<EditorEvent> for Editor {}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Editor {
    /// An editor for `text`, read from `path` (or a new untitled document numbered
    /// `untitled`).
    pub fn new(
        path: Option<PathBuf>,
        text: &str,
        stamp: Option<Stamp>,
        untitled: u32,
        lsp: Entity<Lsp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = cx.global::<Settings>();
        let language = path.as_deref().and_then(language::for_path);
        let doc = Document::new(text, language, settings.indent());
        let focus_handle = cx.focus_handle();
        let subscriptions = vec![
            cx.on_focus(&focus_handle, window, |this, _, cx| this.show_cursor(cx)),
            cx.on_blur(&focus_handle, window, |this, _, cx| this.blurred(cx)),
        ];
        Self {
            focus_handle,
            doc,
            path,
            stamp,
            target: None,
            deleted: false,
            notice_shown: false,
            shown_title: None,
            untitled,
            lsp,
            server: None,
            lsp_version: 0,
            scroll_top: 0.,
            scroll_left: px(0.),
            reveal: None,
            geometry: None,
            cursor_visible: true,
            last_input: Instant::now(),
            drag: None,
            scrollbar_drag: None,
            drag_position: None,
            autoscroll: None,
            whole_word_search: false,
            find: None,
            completion: None,
            completion_task: None,
            hover: None,
            hover_task: None,
            pull_task: None,
            message: None,
            conflict: false,
            disk_check_owed: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn document(&self) -> &Document {
        &self.doc
    }

    /// A place in the text that follows its edits (Back and Forward keep these): see
    /// [`Document::anchor`].
    pub fn anchor(&mut self, offset: usize) -> AnchorId {
        self.doc.anchor(offset)
    }

    /// Where `anchor` is now; `None` once released or evicted.
    pub fn resolve(&self, anchor: AnchorId) -> Option<usize> {
        self.doc.resolve(anchor)
    }

    pub fn release(&mut self, anchor: AnchorId) {
        self.doc.release(anchor);
    }

    pub fn language(&self) -> Option<&'static Language> {
        self.doc.language()
    }

    /// The tab's title: the file name, or "Untitled-N"; "(deleted)" follows the name of a
    /// file gone from disk.
    pub fn title(&self) -> SharedString {
        match &self.path {
            Some(path) => {
                let name = files::display_name(path);
                if self.deleted {
                    format!("{name} (deleted)").into()
                } else {
                    name.into()
                }
            }
            None => format!("Untitled-{}", self.untitled).into(),
        }
    }

    /// Unsaved edits, or a file deleted on disk: either way closing it loses something.
    pub fn is_dirty(&self) -> bool {
        self.doc.is_dirty() || self.deleted
    }

    /// Records where the path led through its symlinks when it was read
    /// ([`files::Loaded::target`]): a save then refuses to write elsewhere if a link is
    /// changed meanwhile.
    pub fn set_target(&mut self, target: PathBuf) {
        self.target = Some(target);
    }

    /// Tells once, after opening, what reading the file changed that saving will keep: its
    /// mixed line endings (or lone `\r`) became the one ending it is saved with.
    pub fn open_notice(&mut self) -> Option<String> {
        if self.notice_shown || !self.doc.had_mixed_endings() {
            return None;
        }
        self.notice_shown = true;
        Some(format!(
            "{} had mixed line endings; they are shown as line breaks and will be saved as {}.",
            self.title(),
            self.doc.line_ending().label()
        ))
    }

    /// Tells the workspace if the title or dirty state changed since it was last told, so
    /// the tab and window title aren't redone for every key.
    fn title_changed(&mut self, cx: &mut Context<Self>) {
        let now = (self.title(), self.is_dirty());
        if self.shown_title.as_ref() != Some(&now) {
            self.shown_title = Some(now);
            cx.emit(EditorEvent::TitleChanged);
        }
    }

    /// The LSP URI of its file.
    pub fn uri(&self) -> Option<String> {
        self.path.as_deref().map(protocol::uri_of)
    }

    /// What `textDocument/didOpen` needs: URI, language id, version and text.
    pub fn lsp_document(&self) -> Option<(String, &'static str, i64, String)> {
        Some((
            self.uri()?,
            self.language()?.lsp_id,
            self.lsp_version,
            self.doc.text_for_server().to_string(),
        ))
    }

    /// Registers the document with its language's server, starting it if needed.
    pub fn attach_server(&mut self, folder: Option<&Path>, cx: &mut Context<Self>) {
        let (Some(path), Some(language)) = (self.path.clone(), self.language()) else {
            return;
        };
        if self.doc.is_large() {
            return;
        }
        let editor = cx.entity().downgrade();
        let rope = self.doc.text_for_server();
        let version = self.lsp_version;
        self.server = self.lsp.update(cx, |lsp, cx| {
            lsp.attach(editor, language, &path, folder, version, &rope, cx)
        });
        self.pull_diagnostics(cx);
        cx.notify();
    }

    /// Tells the server the document is closed.
    pub fn detach_server(&mut self, cx: &mut Context<Self>) {
        if let (Some(server), Some(uri)) = (self.server.take(), self.uri()) {
            let editor = cx.entity().downgrade();
            self.lsp
                .update(cx, |lsp, _| lsp.detach(server, &editor, &uri));
        }
        self.doc.set_diagnostics(Vec::new());
    }

    /// The server's diagnostics for this document, in its current positions.
    pub fn set_diagnostics(
        &mut self,
        list: Vec<protocol::Diagnostic>,
        version: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        // Diagnostics for an older version would land in the wrong places.
        if version.is_some_and(|version| version != self.lsp_version) {
            return;
        }
        let doc = &self.doc;
        let diagnostics = list
            .into_iter()
            .map(|item| {
                // Positions in the text the server knows: past the IME's preedit.
                let start = doc.from_server(item.start);
                let end = doc.from_server(item.end).max(start);
                Diagnostic {
                    range: start..end,
                    severity: item.severity,
                    message: item.message,
                    source: item.source,
                }
            })
            .collect();
        self.doc.set_diagnostics(diagnostics);
        cx.notify();
    }

    /// Saves to its path. A file changed on disk since it was read is the caller's to ask
    /// about first ([`Self::changed_on_disk`]); one deleted there is written again.
    ///
    /// # Errors
    /// If it has no path, writing fails, or its symlinks now lead elsewhere than when it was
    /// read or last written.
    pub fn save(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let path = self
            .path
            .clone()
            .ok_or("Can't save an untitled file. Use Save As to choose a name and location.")?;
        // Nothing at the path, not even a link (deleted, as `check_disk` tells): the save
        // makes the file again there, as for a plain file, rather than refusing because
        // the link that led elsewhere is gone.
        let target = match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            _ => self.target.clone(),
        };
        let saved = self.write(&path, target.as_deref(), cx)?;
        self.saved(saved, cx);
        Ok(())
    }

    /// Saves to `path` and keeps editing it there: its language may change, and with it the
    /// server. The file is written first: if that fails, the editor stays as it was, on its
    /// old path and server.
    ///
    /// # Errors
    /// If writing fails.
    pub fn save_as(
        &mut self,
        path: PathBuf,
        folder: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let saved = self.write(&path, None, cx)?;
        self.detach_server(cx);
        let language = language::for_path(&path);
        self.path = Some(path);
        if language != self.doc.language() {
            self.doc.set_language(language);
        }
        self.saved(saved, cx);
        self.attach_server(folder, cx);
        Ok(())
    }

    /// Writes the text to `path`, ending a composition first.
    fn write(
        &mut self,
        path: &Path,
        target: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> Result<files::Saved, String> {
        self.commit_marked(cx);
        let text = self.doc.text_for_save();
        let mut saved = files::save_file(path, &text, target).map_err(|err| {
            format!(
                "Can't save {}: {err}. Your edits are still in the editor.",
                path.display()
            )
        })?;
        // Without a stamp from the written file, its path's is next best: a later change
        // there still shows, and a metadata-only one, knowing the contents, doesn't.
        saved.stamp = saved.stamp_or_now(&text);
        Ok(saved)
    }

    /// The text was written: it is clean, the server hears of it (with the text, if it
    /// asked), and what the save couldn't keep is told.
    fn saved(&mut self, saved: files::Saved, cx: &mut Context<Self>) {
        self.stamp = saved.stamp;
        self.target = Some(saved.target);
        self.conflict = false;
        self.deleted = false;
        self.doc.mark_saved();
        self.message = saved
            .warning
            .map(|warning| format!("Saved, but {warning}").into());
        if let (Some(server), Some(uri)) = (self.server, self.uri()) {
            let text = self.doc.text_for_server();
            self.lsp
                .update(cx, |lsp, _| lsp.did_save_text(server, &uri, &text));
        }
        self.title_changed(cx);
        cx.notify();
    }

    /// Its file was renamed on disk (from the explorer): follow it to `path` without
    /// writing anything, re-registering with the server of its maybe-new language, as
    /// `save_as` does after writing.
    pub fn moved_to(&mut self, path: PathBuf, folder: Option<&Path>, cx: &mut Context<Self>) {
        self.detach_server(cx);
        let language = language::for_path(&path);
        // A rename moves the ctime but not the contents: what they hashed to stays known,
        // so a later metadata-only change isn't taken for an edit.
        let old = self.stamp;
        self.stamp = files::stamp(&path).ok().map(|new| Stamp {
            contents: old.and_then(|old| old.contents),
            ..new
        });
        self.target = None;
        self.deleted = false;
        self.path = Some(path);
        if language != self.doc.language() {
            self.doc.set_language(language);
        }
        self.conflict = false;
        self.attach_server(folder, cx);
        self.title_changed(cx);
        cx.notify();
    }

    /// The file on disk is not what was last read or written here. One deleted or moved
    /// away isn't: see [`Self::check_disk`].
    pub fn changed_on_disk(&self) -> bool {
        match &self.path {
            Some(path) if self.stamp.is_some() => {
                files::disk_state(path, &self.stamp) == DiskState::Changed
            }
            _ => false,
        }
    }

    /// Looks at the file on disk, on this thread: [`Self::disk_check`], run and applied.
    #[cfg(test)]
    pub fn check_disk(&mut self, cx: &mut Context<Self>) -> DiskState {
        let Some(check) = self.disk_check() else {
            return DiskState::Unchanged;
        };
        let report = check.run();
        let state = report.state;
        self.apply_disk_check(report, cx);
        state
    }

    /// What looking at the file on disk takes, to run off the main thread
    /// ([`DiskCheck::run`]) and give back to [`Self::apply_disk_check`]. `None` for an
    /// untitled file.
    pub fn disk_check(&self) -> Option<DiskCheck> {
        Some(DiskCheck {
            path: self.path.clone()?,
            stamp: self.stamp,
            token: self.reload_token(),
            // Unsaved edits aren't replaced, so their file needn't be read.
            read: !self.doc.is_dirty(),
        })
    }

    /// Takes what a [`DiskCheck`] found. A file deleted or moved away leaves the tab
    /// unsaved and titled "(deleted)", so that closing it asks first and saving writes it
    /// again; one that came back is taken as before. A changed file is reloaded when the
    /// editor is as it was when the check began; one with unsaved edits (made before the
    /// check or while it ran) is marked as in conflict instead. A check overtaken by a
    /// save, a reload or a move is dropped: the next one looks again.
    pub fn apply_disk_check(&mut self, report: DiskReport, cx: &mut Context<Self>) -> DiskOutcome {
        if self.path.as_ref() != Some(&report.path) || self.stamp != report.token.stamp {
            return DiskOutcome::Stale;
        }
        let deleted = report.state == DiskState::Missing;
        let was_deleted = self.deleted;
        if deleted != self.deleted {
            self.deleted = deleted;
            self.title_changed(cx);
            cx.notify();
        }
        match report.state {
            DiskState::Unchanged => DiskOutcome::Unchanged,
            DiskState::Missing => DiskOutcome::Deleted {
                newly: !was_deleted,
            },
            DiskState::Changed => {
                let failed = match report.loaded {
                    Some(Ok(loaded)) => {
                        if self.apply_reload(loaded, report.token, cx) {
                            return DiskOutcome::Reloaded;
                        }
                        None
                    }
                    Some(Err(err)) => Some(err),
                    None => None,
                };
                if let Some(err) = failed
                    && self.doc.is_current(report.token.revision)
                {
                    DiskOutcome::Failed(format!(
                        "Can't reload {}: {err}. The editor's contents are unchanged.",
                        report.path.display()
                    ))
                } else if self.doc.is_dirty() {
                    let newly = !self.conflict;
                    self.conflict = true;
                    DiskOutcome::Conflict { newly }
                } else {
                    // Composing (the preedit isn't an edit, but the text isn't the file's
                    // either): looked at again once the composition ends. Else undone back
                    // to the saved text while the read ran: the next check reloads.
                    if self.doc.marked().is_some() {
                        self.disk_check_owed = true;
                    }
                    DiskOutcome::Stale
                }
            }
        }
    }

    /// Takes the file's new contents from disk, as one undoable step.
    ///
    /// # Errors
    /// If it can't be read.
    pub fn reload(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let path = self
            .path
            .clone()
            .ok_or("Can't reload an untitled file. Save it first.")?;
        let loaded = files::load_file(&path).map_err(|err| {
            format!(
                "Can't reload {}: {err}. The editor's contents are unchanged.",
                path.display()
            )
        })?;
        self.take_loaded(loaded, cx);
        Ok(())
    }

    /// What the editor is now, to give [`Self::apply_reload`] with a read begun now.
    pub fn reload_token(&self) -> ReloadToken {
        ReloadToken {
            stamp: self.stamp,
            revision: self.doc.revision(),
        }
    }

    /// Takes contents read in the background, as [`Self::reload`] does, unless the editor
    /// changed since the read began (`token`): saved meanwhile, or edited. Returns whether
    /// it took them.
    pub fn apply_reload(
        &mut self,
        loaded: files::Loaded,
        token: ReloadToken,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.stamp != token.stamp || !self.doc.is_current(token.revision) {
            return false;
        }
        self.take_loaded(loaded, cx);
        true
    }

    fn take_loaded(&mut self, loaded: files::Loaded, cx: &mut Context<Self>) {
        self.doc.reload(&loaded.text);
        self.stamp = Some(loaded.stamp);
        self.target = Some(loaded.target);
        self.conflict = false;
        self.deleted = false;
        self.edited(cx);
        self.title_changed(cx);
    }

    // ── after every change ────────────────────────────────────────────────────────────

    /// The text changed: the server hears of it, the menus follow, the cursor shows.
    pub(crate) fn edited(&mut self, cx: &mut Context<Self>) {
        let changes = self.doc.take_lsp_changes();
        if let (Some(server), Some(uri), false) = (self.server, self.uri(), changes.is_empty()) {
            self.lsp_version += 1;
            let version = self.lsp_version;
            let text = self.doc.text_for_server();
            self.lsp.update(cx, |lsp, _| {
                lsp.did_change(server, &uri, version, &changes, &text);
            });
            self.pull_diagnostics(cx);
        }
        self.hover = None;
        self.message = None;
        self.refresh_completion(cx);
        self.moved(cx);
        self.title_changed(cx);
        // Every way a composition ends (committed, cancelled, emptied) comes through here.
        if self.disk_check_owed && self.doc.marked().is_none() {
            self.disk_check_owed = false;
            cx.emit(EditorEvent::DiskCheckOwed);
        }
    }

    /// The cursors moved (or the text changed): scroll to them and keep the cursor solid.
    pub(crate) fn moved(&mut self, cx: &mut Context<Self>) {
        self.reveal = Some(Reveal::Newest);
        self.last_input = Instant::now();
        self.cursor_visible = true;
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    /// Every edit goes through here: a composition ends first, and the server hears of each
    /// change at once.
    pub(crate) fn edit(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Document) -> bool) {
        self.commit_marked(cx);
        if f(&mut self.doc) {
            self.edited(cx);
        }
    }

    /// Ends an IME composition, typing what it composed.
    pub(crate) fn commit_marked(&mut self, cx: &mut Context<Self>) {
        if self.doc.commit_marked() {
            self.edited(cx);
        }
    }

    fn motion(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Document)) {
        self.commit_marked(cx);
        f(&mut self.doc);
        self.close_completion();
        self.hover = None;
        self.moved(cx);
    }

    pub(crate) fn show_cursor(&mut self, cx: &mut Context<Self>) {
        if !self.cursor_visible {
            self.cursor_visible = true;
            cx.notify();
        }
    }

    /// Focus left: no drag can continue, and hover dies with the pointer's attention,
    /// along with one still being asked for.
    fn blurred(&mut self, cx: &mut Context<Self>) {
        self.end_drag();
        self.hover = None;
        self.hover_task = None;
        cx.notify();
    }

    /// One tick of the window's blink timer: toggles the cursor unless typing just happened.
    pub fn blink(&mut self, cx: &mut Context<Self>) {
        let typing = self.last_input.elapsed() < BLINK_INTERVAL;
        let visible = typing || !self.cursor_visible;
        if visible != self.cursor_visible {
            self.cursor_visible = visible;
            cx.notify();
        }
    }

    pub(crate) fn tab_width(&self) -> usize {
        self.doc.indent().width
    }

    // ── geometry ──────────────────────────────────────────────────────────────────────

    /// The char offset under `position`, as a click places the cursor.
    pub(crate) fn offset_at(&self, position: Point<Pixels>) -> Option<usize> {
        let geometry = self.geometry?;
        let rope = self.doc.rope();
        let y = (position.y - geometry.bounds.top()) / geometry.line_height + self.scroll_top;
        // Below the last line still lands on it, at that column, as in VS Code.
        let line = whole(y).min(rope.len_lines().saturating_sub(1));
        let x = (position.x - geometry.text_left + self.scroll_left) / geometry.cell_width;
        let col = whole(x + 0.5);
        Some(text::offset_at_column(rope, line, col, self.tab_width()))
    }

    /// The top-left of the cell at `offset` (clamped into the text), in window coordinates.
    pub(crate) fn point_of(&self, offset: usize) -> Option<Point<Pixels>> {
        let geometry = self.geometry?;
        let rope = self.doc.rope();
        let offset = offset.min(rope.len_chars());
        let line = rope.char_to_line(offset);
        let col = text::column(rope, offset, self.tab_width());
        #[expect(
            clippy::cast_precision_loss,
            reason = "line and column counts fit an f32"
        )]
        let (line, col) = (line as f32, col as f32);
        Some(point(
            geometry.text_left + geometry.cell_width * col - self.scroll_left,
            geometry.bounds.top() + geometry.line_height * (line - self.scroll_top),
        ))
    }

    pub(crate) fn max_scroll_top(&self) -> f32 {
        #[expect(clippy::cast_precision_loss, reason = "line counts fit an f32")]
        let last = self.doc.rope().len_lines().saturating_sub(1) as f32;
        last
    }

    fn scroll_by(&mut self, lines: f32, x: Pixels, cx: &mut Context<Self>) {
        self.scroll_top = (self.scroll_top + lines).clamp(0., self.max_scroll_top());
        self.scroll_left = (self.scroll_left + x).max(px(0.));
        self.reveal = None;
        self.hover = None;
        self.hover_task = None;
        cx.notify();
    }

    fn page(&self) -> isize {
        self.geometry
            .map_or(20, |geometry| {
                geometry.visible_lines.saturating_sub(1).max(1)
            })
            .cast_signed()
    }

    // ── actions ───────────────────────────────────────────────────────────────────────

    fn undo(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.close_completion();
        self.edit(cx, Document::undo);
    }

    fn redo(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.close_completion();
        self.edit(cx, Document::redo);
    }

    fn copy(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        write_clipboard(ops::copy(&self.doc), cx);
    }

    fn cut(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let mut copied = None;
        self.edit(cx, |doc| {
            copied = Some(ops::cut(doc));
            true
        });
        if let Some(copied) = copied {
            write_clipboard(copied, cx);
        }
    }

    fn paste(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(text) = item.text() else {
            return;
        };
        let (lines, parts) = read_clipboard_metadata(item.metadata().map(String::as_str));
        self.close_completion();
        self.edit(cx, |doc| ops::paste(doc, &text, lines, parts.as_deref()));
    }

    fn newline(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.close_completion();
        self.edit(cx, ops::newline);
    }

    fn tab(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, ops::tab);
    }

    fn backspace(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, ops::backspace);
    }

    fn delete(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, ops::delete);
    }

    fn delete_word_left(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::delete_to(doc, movement::word_left));
    }

    fn delete_word_right(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::delete_to(doc, movement::word_right));
    }

    fn delete_to_line_start(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::delete_to(doc, ops::line_start_or_break));
    }

    fn delete_to_line_end(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::delete_to(doc, ops::line_end_or_break));
    }

    fn toggle_line_comment(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, ops::toggle_line_comment);
    }

    fn indent(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, ops::indent_lines);
    }

    fn outdent(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, ops::outdent_lines);
    }

    fn move_line_up(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::move_lines(doc, true));
    }

    fn move_line_down(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::move_lines(doc, false));
    }

    fn copy_line_up(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::copy_lines(doc, false));
    }

    fn copy_line_down(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::copy_lines(doc, true));
    }

    fn delete_line(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, ops::delete_lines);
    }

    fn insert_line_below(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::insert_line(doc, true));
    }

    fn insert_line_above(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |doc| ops::insert_line(doc, false));
    }

    fn select_all(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, ops::select_all);
        self.reveal = None;
    }

    fn expand_line_selection(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, ops::expand_line_selection);
    }

    fn add_next_occurrence(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.doc.selections().len() == 1 && self.doc.selections().primary().is_empty() {
            self.whole_word_search = true;
        } else if self.doc.selections().len() == 1 {
            self.whole_word_search = false;
        }
        let whole_word = self.whole_word_search;
        self.motion(cx, |doc| {
            ops::add_next_occurrence(doc, whole_word);
        });
    }

    fn select_all_occurrences(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, ops::select_all_occurrences);
    }

    fn add_cursor_above(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            ops::add_cursor_vertically(doc, true);
        });
    }

    fn add_cursor_below(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            ops::add_cursor_vertically(doc, false);
        });
    }

    /// Escape: closes the innermost thing open, else leaves one cursor.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_some() {
            self.close_completion();
        } else if self.hover.is_some() {
            self.hover = None;
        } else if self.find.is_some() {
            self.close_find(window, cx);
        } else if !ops::keep_primary(&mut self.doc) {
            return;
        }
        self.moved(cx);
    }

    fn move_by(
        &mut self,
        extend: bool,
        cx: &mut Context<Self>,
        to: fn(&ropey::Rope, usize) -> usize,
    ) {
        self.motion(cx, |doc| {
            ops::move_heads(doc, extend, |rope, selection| to(rope, selection.head));
        });
    }

    fn vertical(&mut self, lines: isize, extend: bool, cx: &mut Context<Self>) {
        self.motion(cx, |doc| ops::move_vertically(doc, lines, extend));
    }

    fn move_left(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            ops::move_heads(doc, false, |_, selection| movement::left(selection, false));
        });
    }

    fn move_right(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            ops::move_heads(doc, false, |rope, selection| {
                movement::right(rope, selection, false)
            });
        });
    }

    fn select_left(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            ops::move_heads(doc, true, |_, selection| movement::left(selection, true));
        });
    }

    fn select_right(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            ops::move_heads(doc, true, |rope, selection| {
                movement::right(rope, selection, true)
            });
        });
    }

    fn move_up(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(-1, false, cx);
    }

    fn move_down(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(1, false, cx);
    }

    fn select_up(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(-1, true, cx);
    }

    fn select_down(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(1, true, cx);
    }

    fn page_up(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let page = self.page();
        self.scroll_top = (self.scroll_top - f(page.unsigned_abs())).max(0.);
        self.vertical(-page, false, cx);
    }

    fn page_down(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let page = self.page();
        self.scroll_top = (self.scroll_top + f(page.unsigned_abs())).min(self.max_scroll_top());
        self.vertical(page, false, cx);
    }

    fn select_page_up(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let page = self.page();
        self.vertical(-page, true, cx);
    }

    fn select_page_down(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let page = self.page();
        self.vertical(page, true, cx);
    }

    fn move_word_left(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(false, cx, movement::word_left);
    }

    fn move_word_right(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(false, cx, movement::word_right);
    }

    fn select_word_left(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(true, cx, movement::word_left);
    }

    fn select_word_right(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(true, cx, movement::word_right);
    }

    fn move_to_line_start(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(false, cx, movement::home);
    }

    fn move_to_line_end(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(false, cx, movement::end);
    }

    fn select_to_line_start(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(true, cx, movement::home);
    }

    fn select_to_line_end(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(true, cx, movement::end);
    }

    /// ⌃A: column 1, whatever the indentation (VS Code's `cursorLineStart`), where Home
    /// goes to the first non-blank first.
    fn move_to_line_beginning(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(false, cx, movement::line_start);
    }

    fn select_to_line_beginning(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.move_by(true, cx, movement::line_start);
    }

    fn move_to_start(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            doc.set_selections(Selections::single(Selection::cursor(0)));
        });
    }

    fn move_to_end(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            let end = doc.rope().len_chars();
            doc.set_selections(Selections::single(Selection::cursor(end)));
        });
    }

    fn select_to_start(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            let anchor = doc.selections().primary().anchor;
            doc.set_selections(Selections::single(Selection::new(anchor, 0)));
        });
    }

    fn select_to_end(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.motion(cx, |doc| {
            let anchor = doc.selections().primary().anchor;
            let end = doc.rope().len_chars();
            doc.set_selections(Selections::single(Selection::new(anchor, end)));
        });
    }

    /// Puts a single cursor (or selection) at `range` and scrolls it to the middle, as a
    /// jump does.
    pub fn select_and_center(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.commit_marked(cx);
        let len = self.doc.rope().len_chars();
        let range = range.start.min(len)..range.end.min(len);
        ops::select_range(&mut self.doc, range.clone());
        self.close_completion();
        self.moved(cx);
        self.reveal = Some(Reveal::Center(range.start));
    }

    /// Jumps to an LSP position (Go to Definition from another file, Go to Line).
    pub fn go_to(&mut self, start: Position, end: Position, cx: &mut Context<Self>) {
        let range = self.doc.from_server(start)..self.doc.from_server(end);
        self.select_and_center(range, cx);
    }

    /// Goes to line `line` (1-based), at `column` if given: a jump, which Go Back returns
    /// from.
    pub fn go_to_line(&mut self, line: usize, column: Option<usize>, cx: &mut Context<Self>) {
        let from = self.doc.selections().primary().head;
        self.place_at_line(line, column, cx);
        cx.emit(EditorEvent::Jumped(from));
    }

    /// Puts the cursor on line `line` (1-based), at `column` if given, and centers it, without
    /// it counting as a jump: for a file reopened where it was left, not a place to go back
    /// from.
    pub fn place_at_line(&mut self, line: usize, column: Option<usize>, cx: &mut Context<Self>) {
        let rope = self.doc.rope();
        let line = line.saturating_sub(1).min(rope.len_lines() - 1);
        let start = rope.line_to_char(line);
        let offset = match column {
            Some(column) => (start + column.saturating_sub(1)).min(text::line_end(rope, line)),
            None => movement::home(rope, start).max(start),
        };
        self.select_and_center(offset..offset, cx);
    }

    /// Where the primary cursor is, in 1-based character columns, as the status bar shows
    /// it and [`Self::go_to_line`] reads it back: a tab is one column, as in VS Code.
    pub fn cursor_position(&self) -> (usize, usize) {
        let rope = self.doc.rope();
        let head = self.doc.selections().primary().head;
        let line = rope.char_to_line(head);
        (line + 1, head - rope.line_to_char(line) + 1)
    }

    // ── mouse ─────────────────────────────────────────────────────────────────────────

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Control-click is the Mac's right click.
        if event.modifiers.control {
            self.context_click(event.position, window, cx);
            return;
        }
        window.focus(&self.focus_handle);
        if let Some(track) = self.geometry.and_then(|geometry| geometry.scrollbar)
            && track.contains(&event.position)
        {
            self.start_scrollbar_drag(event.position, cx);
            return;
        }
        let Some(offset) = self.offset_at(event.position) else {
            return;
        };
        self.commit_marked(cx);
        self.close_completion();
        self.hover = None;
        let rope = self.doc.rope().clone();
        let modifiers = event.modifiers;
        if modifiers.platform && event.click_count == 1 {
            self.doc
                .set_selections(Selections::single(Selection::cursor(offset)));
            self.moved(cx);
            self.go_to_definition_at(offset, window, cx);
            return;
        }
        let adding = modifiers.alt;
        let (anchor, head, mode) = match event.click_count {
            2 => {
                let word = movement::word_at(&rope, offset);
                (word.start, word.end, DragMode::Word(word))
            }
            3.. => {
                let line = rope.char_to_line(offset);
                let start = rope.line_to_char(line);
                let end = if line + 1 < rope.len_lines() {
                    rope.line_to_char(line + 1)
                } else {
                    rope.len_chars()
                };
                (start, end, DragMode::Line(start..end))
            }
            _ if modifiers.shift => {
                let anchor = self.doc.selections().newest().anchor;
                (anchor, offset, DragMode::Char)
            }
            _ => (offset, offset, DragMode::Char),
        };
        let mut selections = if adding {
            self.doc.selections().clone()
        } else {
            Selections::single(Selection::cursor(0))
        };
        let selection = Selection::new(anchor, head);
        if adding {
            selections.add(selection);
        } else {
            selections = Selections::single(selection);
        }
        self.doc.set_selections(selections);
        self.drag = Some(Drag {
            anchor,
            mode,
            adding,
        });
        self.moved(cx);
    }

    /// A right click (or Control-click): the cursor moves there unless it lands in a
    /// selection, which the menu then acts on, and the workspace shows the menu.
    fn context_click(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Keeps the menu's focus: without it, the editor takes focus back after this
        // handler runs.
        window.prevent_default();
        let on_scrollbar = self
            .geometry
            .and_then(|geometry| geometry.scrollbar)
            .is_some_and(|track| track.contains(&position));
        if !on_scrollbar && let Some(offset) = self.offset_at(position) {
            let selected = self.doc.selections().iter().any(|selection| {
                !selection.is_empty() && (selection.start()..=selection.end()).contains(&offset)
            });
            if !selected {
                self.motion(cx, |doc| {
                    doc.set_selections(Selections::single(Selection::cursor(offset)));
                });
            }
        }
        cx.emit(EditorEvent::ContextMenu { position });
    }

    /// The pointer moved over the editor: a drag is the window-level listener's
    /// ([`Self::window_mouse_move`]), so this only hovers.
    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.drag.is_none() && self.scrollbar_drag.is_none() {
            self.hover_at(event.position, event.modifiers.platform, window, cx);
        }
    }

    fn dragging(&self) -> bool {
        self.drag.is_some() || self.scrollbar_drag.is_some()
    }

    /// The pointer moved anywhere in the window: a drag that began here follows it past the
    /// editor's edges, where the editor's own handlers don't hear it.
    fn window_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !event.dragging() {
            // The button went up where no release was heard (outside the window).
            self.end_drag();
            return;
        }
        if self.scrollbar_drag.is_some() {
            self.drag_scrollbar(event.position, cx);
            return;
        }
        self.drag_position = Some(event.position);
        self.drag_to(event.position, cx);
        if self.overshoot(event.position) != px(0.) && self.autoscroll.is_none() {
            self.start_autoscroll(cx);
        }
    }

    /// The button went up: any drag ends.
    fn end_drag(&mut self) {
        self.drag = None;
        self.scrollbar_drag = None;
        self.drag_position = None;
        self.autoscroll = None;
    }

    /// How far `position` is above (negative) or below the editor; zero inside it.
    fn overshoot(&self, position: Point<Pixels>) -> Pixels {
        let Some(geometry) = self.geometry else {
            return px(0.);
        };
        let bounds = geometry.bounds;
        if position.y < bounds.top() {
            position.y - bounds.top()
        } else if position.y > bounds.bottom() {
            position.y - bounds.bottom()
        } else {
            px(0.)
        }
    }

    /// Scrolls a frame at a time while the drag is held above or below the editor.
    fn start_autoscroll(&mut self, cx: &mut Context<Self>) {
        self.autoscroll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(AUTOSCROLL_INTERVAL).await;
                let going = this
                    .update(cx, |this, cx| {
                        let going = this.autoscroll_step(cx);
                        if !going {
                            this.autoscroll = None;
                        }
                        going
                    })
                    .unwrap_or(false);
                if !going {
                    break;
                }
            }
        }));
    }

    /// One frame of autoscroll: faster the farther the pointer is past the edge, and the
    /// selection follows to the line now at that edge. Returns whether to go on.
    fn autoscroll_step(&mut self, cx: &mut Context<Self>) -> bool {
        let (Some(geometry), Some(position), true) =
            (self.geometry, self.drag_position, self.drag.is_some())
        else {
            return false;
        };
        let over = self.overshoot(position);
        if over == px(0.) {
            return false;
        }
        let lines = over / geometry.line_height / 2.;
        let lines = lines.signum() * lines.abs().clamp(0.25, 8.);
        self.scroll_top = (self.scroll_top + lines).clamp(0., self.max_scroll_top());
        self.drag_to(position, cx);
        true
    }

    /// Extends the dragged selection to `position`. Past the top or bottom edge it goes to
    /// the line at that edge, and the autoscroll does the scrolling.
    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let (Some(drag), Some(geometry)) = (self.drag.clone(), self.geometry) else {
            return;
        };
        let outside = self.overshoot(position) != px(0.);
        let bounds = geometry.bounds;
        let edge = point(
            position.x,
            // Not `clamp`: an editor shorter than half a line would panic it.
            position
                .y
                .min(bounds.bottom() - geometry.line_height / 2.)
                .max(bounds.top()),
        );
        let Some(offset) = self.offset_at(edge) else {
            return;
        };
        let rope = self.doc.rope().clone();
        let (anchor, head) = match &drag.mode {
            DragMode::Char => (drag.anchor, offset),
            DragMode::Word(first) => {
                let word = movement::word_at(&rope, offset);
                if offset < first.start {
                    (first.end, word.start)
                } else {
                    (first.start, word.end.max(first.end))
                }
            }
            DragMode::Line(first) => {
                let line = rope.char_to_line(offset);
                let start = rope.line_to_char(line);
                let end = if line + 1 < rope.len_lines() {
                    rope.line_to_char(line + 1)
                } else {
                    rope.len_chars()
                };
                if start < first.start {
                    (first.end, start)
                } else {
                    (first.start, end)
                }
            }
        };
        let mut selections = self.doc.selections().clone();
        if drag.adding {
            let newest = selections.newest().id;
            selections.map(|selection| {
                if selection.id == newest {
                    Selection {
                        anchor,
                        head,
                        ..*selection
                    }
                } else {
                    *selection
                }
            });
        } else {
            selections = Selections::single(Selection::new(anchor, head));
        }
        self.doc.set_selections(selections);
        self.moved(cx);
        if outside {
            // The autoscroll moves the view; revealing the head would fight it.
            self.reveal = None;
        }
    }

    fn start_scrollbar_drag(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some((thumb, _)) = self.scrollbar_thumb() else {
            return;
        };
        let grab = if thumb.contains(&position) {
            position.y - thumb.top()
        } else {
            thumb.size.height / 2.
        };
        self.scrollbar_drag = Some(grab);
        self.drag_scrollbar(position, cx);
    }

    fn drag_scrollbar(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let (Some(grab), Some((thumb, track))) = (self.scrollbar_drag, self.scrollbar_thumb())
        else {
            return;
        };
        let travel = (track.size.height - thumb.size.height).max(px(1.));
        let fraction = ((position.y - grab - track.top()) / travel).clamp(0., 1.);
        self.scroll_top = fraction * self.max_scroll_top();
        self.reveal = None;
        cx.notify();
    }

    /// The scrollbar's thumb and track, when there is a scrollbar.
    pub(crate) fn scrollbar_thumb(&self) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
        let geometry = self.geometry?;
        let track = geometry.scrollbar?;
        #[expect(clippy::cast_precision_loss, reason = "line counts fit an f32")]
        let (lines, visible) = (
            self.doc.rope().len_lines() as f32 + geometry.visible_lines as f32 - 1.,
            geometry.visible_lines as f32,
        );
        let height = (track.size.height * (visible / lines)).max(px(24.));
        let travel = track.size.height - height;
        let top = track.top() + travel * (self.scroll_top / self.max_scroll_top().max(1.));
        Some((
            Bounds::new(
                point(track.left(), top),
                gpui::size(track.size.width, height),
            ),
            track,
        ))
    }

    fn scroll_wheel(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(geometry) = self.geometry else {
            return;
        };
        let (lines, x) = match event.delta {
            ScrollDelta::Pixels(delta) => (-delta.y / geometry.line_height, -delta.x),
            ScrollDelta::Lines(delta) => (-delta.y * 3., geometry.cell_width * (-delta.x * 3.)),
        };
        // A mostly vertical swipe doesn't drift sideways.
        let x = if x.abs() * 2. < geometry.line_height * lines.abs() {
            px(0.)
        } else {
            x
        };
        self.scroll_by(lines, x, cx);
    }

    /// The editor proper: its key context, input and mouse handlers, and the element.
    fn render_editor(&mut self, cx: &mut Context<Self>) -> Stateful<gpui::Div> {
        let mut context = KeyContext::new_with_defaults();
        context.add("Editor");
        if self.completion.is_some() {
            context.add("completing");
        }
        let root = div()
            .id("editor")
            .key_context(context)
            .track_focus(&self.focus_handle)
            .size_full()
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.context_click(event.position, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_scroll_wheel(cx.listener(Self::scroll_wheel));
        let root = bind_editing(root, cx);
        let root = bind_motion(root, cx);
        bind_language(root, cx)
            .child(EditorElement::new(cx.entity()))
            .child(drag_listeners(cx.entity()))
    }
}

/// Hears a drag's moves and its release anywhere in the window (capture phase, once per
/// event): past the editor's edges its own handlers don't. Window listeners live one
/// frame, so this registers them at every paint; the move listener is there even when no
/// drag is, as a press's first moves arrive before the next frame.
fn drag_listeners(editor: Entity<Editor>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, (), window, _| {
            let mover = editor.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && mover.read(cx).dragging() {
                    mover.update(cx, |editor, cx| editor.window_mouse_move(event, cx));
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture
                    && event.button == MouseButton::Left
                    && editor.read(cx).dragging()
                {
                    editor.update(cx, |editor, _| editor.end_drag());
                }
            });
        },
    )
    .absolute()
    .size_0()
}

/// Clipboard metadata marking whole lines copied from bare cursors.
const WHOLE_LINES: &str = "kiled-whole-lines";
/// Clipboard metadata prefix for a multi-cursor copy: each part's length in chars, comma
/// separated, so a paste into as many cursors gives each its own (VS Code's
/// `multicursorText`). Plain text from elsewhere carries none and spreads by its lines.
const PARTS: &str = "kiled-parts:";

fn write_clipboard(copied: ops::Copied, cx: &mut App) {
    let item = match clipboard_metadata(&copied) {
        Some(meta) => ClipboardItem::new_string_with_metadata(copied.text, meta),
        None => ClipboardItem::new_string(copied.text),
    };
    cx.write_to_clipboard(item);
}

fn clipboard_metadata(copied: &ops::Copied) -> Option<String> {
    if copied.whole_lines {
        return Some(WHOLE_LINES.to_owned());
    }
    let parts = copied.parts.as_ref()?;
    let lengths: Vec<String> = parts.iter().map(ToString::to_string).collect();
    Some(format!("{PARTS}{}", lengths.join(",")))
}

/// Whole lines, and a multi-cursor copy's part lengths, from the clipboard's metadata.
fn read_clipboard_metadata(meta: Option<&str>) -> (bool, Option<Vec<usize>>) {
    let Some(meta) = meta else {
        return (false, None);
    };
    if meta == WHOLE_LINES {
        return (true, None);
    }
    let parts = meta.strip_prefix(PARTS).and_then(|lengths| {
        lengths
            .split(',')
            .map(|length| length.parse().ok())
            .collect::<Option<Vec<usize>>>()
    });
    (false, parts)
}

macro_rules! bind {
    ($root:expr, $cx:expr, { $($action:ty => $method:ident),* $(,)? }) => {
        $root $(.on_action($cx.listener(|this: &mut Editor, _: &$action, window, cx| {
            this.$method(window, cx);
        })))*
    };
}

fn bind_editing(root: Stateful<gpui::Div>, cx: &mut Context<Editor>) -> Stateful<gpui::Div> {
    bind!(root, cx, {
        Undo => undo,
        Redo => redo,
        Cut => cut,
        Copy => copy,
        Paste => paste,
        Newline => newline,
        Tab => tab,
        Backspace => backspace,
        Delete => delete,
        DeleteWordLeft => delete_word_left,
        DeleteWordRight => delete_word_right,
        DeleteToLineStart => delete_to_line_start,
        DeleteToLineEnd => delete_to_line_end,
        ToggleLineComment => toggle_line_comment,
        Indent => indent,
        Outdent => outdent,
        MoveLineUp => move_line_up,
        MoveLineDown => move_line_down,
        CopyLineUp => copy_line_up,
        CopyLineDown => copy_line_down,
        DeleteLine => delete_line,
        InsertLineBelow => insert_line_below,
        InsertLineAbove => insert_line_above,
        SelectAll => select_all,
        ExpandLineSelection => expand_line_selection,
        AddNextOccurrence => add_next_occurrence,
        SelectAllOccurrences => select_all_occurrences,
        AddCursorAbove => add_cursor_above,
        AddCursorBelow => add_cursor_below,
        Cancel => cancel,
    })
}

fn bind_motion(root: Stateful<gpui::Div>, cx: &mut Context<Editor>) -> Stateful<gpui::Div> {
    bind!(root, cx, {
        MoveLeft => move_left,
        MoveRight => move_right,
        MoveUp => move_up,
        MoveDown => move_down,
        SelectLeft => select_left,
        SelectRight => select_right,
        SelectUp => select_up,
        SelectDown => select_down,
        MoveWordLeft => move_word_left,
        MoveWordRight => move_word_right,
        SelectWordLeft => select_word_left,
        SelectWordRight => select_word_right,
        MoveToLineStart => move_to_line_start,
        MoveToLineEnd => move_to_line_end,
        SelectToLineStart => select_to_line_start,
        SelectToLineEnd => select_to_line_end,
        MoveToLineBeginning => move_to_line_beginning,
        SelectToLineBeginning => select_to_line_beginning,
        MoveToStart => move_to_start,
        MoveToEnd => move_to_end,
        SelectToStart => select_to_start,
        SelectToEnd => select_to_end,
        PageUp => page_up,
        PageDown => page_down,
        SelectPageUp => select_page_up,
        SelectPageDown => select_page_down,
    })
}

fn bind_language(root: Stateful<gpui::Div>, cx: &mut Context<Editor>) -> Stateful<gpui::Div> {
    bind!(root, cx, {
        GoToDefinition => go_to_definition,
        NextProblem => next_problem,
        PreviousProblem => previous_problem,
        TriggerSuggest => trigger_suggest,
        ShowHover => show_hover,
        FormatDocument => format_document,
        CompletionNext => completion_next,
        CompletionPrevious => completion_previous,
        CompletionNextPage => completion_next_page,
        CompletionPreviousPage => completion_previous_page,
        CompletionAccept => completion_accept,
        CompletionDismiss => completion_dismiss,
    })
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_find(cx);
        let editor = self.render_editor(cx);
        let find = self.render_find(window, cx);
        let completion = self.render_completion(cx);
        let hover = self.render_hover(cx);
        div()
            .id("editor-view")
            .relative()
            .size_full()
            .on_action(cx.listener(|this, _: &Find, window, cx| this.open_find(false, window, cx)))
            .on_action(
                cx.listener(|this, _: &Replace, window, cx| this.open_find(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &FindNext, window, cx| this.find_step(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &FindPrevious, window, cx| this.find_step(false, window, cx)),
            )
            .child(editor)
            .children(find)
            .children(completion)
            .children(hover)
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let rope = self.doc.rope();
        let range = chars_from_utf16(rope, &range);
        actual.replace(utf16_from_chars(rope, &range));
        Some(rope.slice(range).to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let primary = *self.doc.selections().primary();
        Some(UTF16Selection {
            range: utf16_from_chars(self.doc.rope(), &primary.range()),
            reversed: primary.reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.doc
            .marked()
            .map(|range| utf16_from_chars(self.doc.rope(), &range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.commit_marked(cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let composed = self.doc.marked().is_some();
        let typed_text = typeable(text);
        // Only control characters: a shortcut nothing handled, not an edit (a range it
        // would replace stays).
        if typed_text.is_empty() && !text.is_empty() && !composed {
            return;
        }
        let text = typed_text.as_ref();
        if composed {
            // The composition ends: its preedit goes, and what it produced is typed.
            self.doc.cancel_marked();
        } else if let Some(range) = range {
            let range = chars_from_utf16(self.doc.rope(), &range);
            let mut selections = self.doc.selections().clone();
            selections.keep_primary();
            selections.map(|selection| selection.with_range(range.clone()));
            self.doc.set_selections(selections);
        }
        let mut chars = text.chars();
        let typed = match (chars.next(), chars.next()) {
            (Some(ch), None) => ops::type_char(&mut self.doc, ch),
            _ => ops::insert(&mut self.doc, text),
        };
        if typed || composed {
            self.edited(cx);
        }
        if typed {
            self.typed(text, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = typeable(text);
        let text = text.as_ref();
        let rope = self.doc.rope();
        let range = range.map(|range| chars_from_utf16(rope, &range));
        let selected = selected.map(|selected| {
            let to_chars = |units: usize| {
                let mut seen = 0;
                text.chars()
                    .take_while(|ch| {
                        seen += ch.len_utf16();
                        seen <= units
                    })
                    .count()
            };
            to_chars(selected.start)..to_chars(selected.end)
        });
        self.close_completion();
        // A selection it replaces is deleted for real, so the server hears of it.
        self.doc.set_marked(range, text, selected);
        self.edited(cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = chars_from_utf16(self.doc.rope(), &range);
        let origin = self.point_of(range.start)?;
        let geometry = self.geometry?;
        Some(Bounds::new(
            origin,
            gpui::size(geometry.cell_width, geometry.line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.offset_at(position)?;
        Some(self.doc.rope().char_to_utf16_cu(offset))
    }
}

/// A UTF-16 range of the whole text (as the IME counts) as chars, clamped and ordered.
/// `text` without the control characters an unhandled shortcut can arrive as (Ctrl-- comes
/// in as `insertText` of U+001F, say): only tab and newline are typed.
fn typeable(text: &str) -> std::borrow::Cow<'_, str> {
    let keep = |ch: &char| !ch.is_control() || matches!(ch, '\t' | '\n');
    if text.chars().all(|ch| keep(&ch)) {
        text.into()
    } else {
        text.chars().filter(keep).collect::<String>().into()
    }
}

fn chars_from_utf16(rope: &ropey::Rope, range: &Range<usize>) -> Range<usize> {
    let total = rope.len_utf16_cu();
    let a = rope.utf16_cu_to_char(range.start.min(total));
    let b = rope.utf16_cu_to_char(range.end.min(total));
    a.min(b)..a.max(b)
}

fn utf16_from_chars(rope: &ropey::Rope, range: &Range<usize>) -> Range<usize> {
    rope.char_to_utf16_cu(range.start)..rope.char_to_utf16_cu(range.end)
}

#[cfg(test)]
pub(crate) mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;
    use crate::theme::Theme;

    pub(crate) fn editor_with<'a>(
        text: &str,
        path: Option<&str>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Editor>, &'a mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_global(Settings::default());
            cx.bind_keys(crate::keymap::bindings(&crate::keymap::resolve(None).0));
            cx.bind_keys(bindings());
            cx.bind_keys(crate::text_field::bindings());
            cx.bind_keys(crate::find::bindings());
        });
        let text = text.to_owned();
        let path = path.map(PathBuf::from);
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let lsp = cx.new(Lsp::new);
            let editor = Editor::new(path, &text, None, 1, lsp, window, cx);
            window.focus(&editor.focus_handle);
            editor
        });
        cx.run_until_parked();
        (editor, cx)
    }

    fn text(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> String {
        editor.read_with(cx, |editor, _| editor.doc.rope().to_string())
    }

    #[gpui::test]
    fn typing_should_go_through_the_input_handler_and_pair_brackets(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("", Some("a.rs"), cx);
        cx.simulate_input("fn f(");
        assert_eq!(text(&editor, cx), "fn f()");
    }

    #[gpui::test]
    fn the_default_keys_should_edit_like_vs_code(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("one\ntwo\n", Some("a.rs"), cx);
        // Alt-Down moves the line, Cmd-/ comments it, Cmd-Z undoes the comment.
        cx.simulate_keystrokes("alt-down cmd-/");
        let commented = text(&editor, cx);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(
            (commented, text(&editor, cx)),
            ("two\n// one\n".to_owned(), "two\none\n".to_owned())
        );
    }

    #[gpui::test]
    fn cmd_d_should_add_the_next_occurrence_and_typing_replace_both(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("let a = a + b;", Some("a.rs"), cx);
        editor.update(cx, |editor, _| {
            editor
                .doc
                .set_selections(Selections::single(Selection::cursor(4)));
        });
        cx.simulate_keystrokes("cmd-d cmd-d");
        cx.simulate_input("x");
        assert_eq!(text(&editor, cx), "let x = x + b;");
    }

    #[gpui::test]
    fn copy_without_a_selection_should_copy_the_line(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("first\nsecond\n", None, cx);
        cx.simulate_keystrokes("cmd-c down cmd-v");
        assert_eq!(text(&editor, cx), "first\nfirst\nsecond\n");
    }

    #[gpui::test]
    fn a_multi_cursor_copy_should_paste_one_part_per_cursor(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("a\nb c\nx y", None, cx);
        editor.update(cx, |editor, _| {
            editor.doc.set_selections(Selections::from_vec(
                vec![Selection::new(0, 3), Selection::new(4, 5)],
                0,
            ));
        });
        cx.simulate_keystrokes("cmd-c");
        editor.update(cx, |editor, _| {
            editor.doc.set_selections(Selections::from_vec(
                vec![Selection::cursor(6), Selection::cursor(8)],
                0,
            ));
        });
        cx.simulate_keystrokes("cmd-v");
        // Three lines of text into two cursors: only the copy's own record of its two
        // parts spreads it.
        assert_eq!(text(&editor, cx), "a\nb c\na\nbx cy");
    }

    #[gpui::test]
    fn ctrl_a_should_go_to_column_one_where_home_stops_at_the_indent(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("    ab", None, cx);
        let head = |editor: &Entity<Editor>, cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.doc.selections().primary().head)
        };
        cx.simulate_keystrokes("cmd-right home");
        let home = head(&editor, cx);
        cx.simulate_keystrokes("cmd-right ctrl-a");
        let ctrl_a = head(&editor, cx);
        assert_eq!((home, ctrl_a), (4, 0));
    }

    #[gpui::test]
    fn control_characters_from_the_input_handler_should_not_be_typed(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("xy", None, cx);
        editor.update_in(cx, |editor, window, cx| {
            // An unhandled Ctrl-- arrives as U+001F, over the selected "x" here.
            editor.replace_text_in_range(Some(0..1), "\u{1f}", window, cx);
            editor.replace_text_in_range(None, "a\u{7}\tb\n", window, cx);
            editor.replace_and_mark_text_in_range(None, "\u{1b}c", None, window, cx);
            editor.unmark_text(window, cx);
        });
        assert_eq!(text(&editor, cx), "a\tb\ncxy");
    }

    #[gpui::test]
    fn ime_composition_should_commit_as_one_typed_step(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("x", None, cx);
        editor.update_in(cx, |editor, window, cx| {
            editor
                .doc
                .set_selections(Selections::single(Selection::cursor(1)));
            editor.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
            editor.replace_text_in_range(None, "中", window, cx);
        });
        let typed = text(&editor, cx);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(
            (typed, text(&editor, cx)),
            ("x中".to_owned(), "x".to_owned())
        );
    }

    #[gpui::test]
    fn ime_over_a_selection_should_tell_the_server_and_undo_to_the_selection(
        cx: &mut TestAppContext,
    ) {
        let (editor, cx) = editor_with("hello world", None, cx);
        let unsent = editor.update_in(cx, |editor, window, cx| {
            editor
                .doc
                .set_selections(Selections::single(Selection::new(0, 5)));
            editor.replace_and_mark_text_in_range(None, "n", None, window, cx);
            let unsent = editor.doc.take_lsp_changes().len();
            editor.replace_text_in_range(None, "你", window, cx);
            unsent
        });
        let typed = text(&editor, cx);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(
            (unsent, typed, text(&editor, cx)),
            (0, "你 world".to_owned(), "hello world".to_owned())
        );
    }

    #[gpui::test]
    fn a_click_that_ends_a_composition_should_tell_the_server(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("x\ny\n", Some("a.rs"), cx);
        let opened = editor.update_in(cx, |editor, window, cx| {
            editor
                .doc
                .set_selections(Selections::single(Selection::cursor(1)));
            editor.replace_and_mark_text_in_range(None, "zh", None, window, cx);
            editor.lsp_document().map(|(.., text)| text)
        });
        let below = editor.read_with(cx, |editor, _| editor.point_of(3).unwrap());
        cx.simulate_click(point(below.x + px(1.), below.y + px(2.)), Modifiers::none());
        let unsent = editor.update(cx, |editor, _| editor.doc.take_lsp_changes().len());
        assert_eq!(
            (opened, unsent, text(&editor, cx)),
            (Some("x\ny\n".to_owned()), 0, "xzh\ny\n".to_owned())
        );
    }

    #[gpui::test]
    fn a_shrinking_preedit_should_leave_nothing_drawn_past_the_end(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("hello world", None, cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("world");
        editor.update_in(cx, |editor, window, cx| {
            editor
                .doc
                .set_selections(Selections::single(Selection::new(0, 5)));
            editor.replace_and_mark_text_in_range(None, "ni", None, window, cx);
        });
        cx.run_until_parked();
        let shown = editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "", None, window, cx);
            editor
                .find
                .as_ref()
                .and_then(|find| find.matches.first().cloned())
        });
        cx.run_until_parked();
        let found = editor.read_with(cx, |editor, _| {
            (
                editor
                    .find
                    .as_ref()
                    .and_then(|find| find.matches.first().cloned()),
                editor.point_of(99).is_some(),
            )
        });
        assert_eq!(
            (shown, found, text(&editor, cx)),
            (Some(3..8), (Some(1..6), true), " world".to_owned())
        );
    }

    #[gpui::test]
    fn alt_click_should_add_a_cursor(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("aaaa\nbbbb\n", None, cx);
        cx.run_until_parked();
        let (first, second) = editor.read_with(cx, |editor, _| {
            (editor.point_of(1).unwrap(), editor.point_of(7).unwrap())
        });
        let lh = editor.read_with(cx, |editor, _| editor.geometry.unwrap().line_height);
        let inside = |p: Point<Pixels>| point(p.x + px(1.), p.y + lh / 2.);
        cx.simulate_click(inside(first), Modifiers::none());
        cx.simulate_click(inside(second), Modifiers::alt());
        cx.simulate_input("X");
        assert_eq!(text(&editor, cx), "aXaaa\nbbXbb\n");
    }

    #[gpui::test]
    fn cursor_position_should_count_a_tab_as_one_column_and_round_trip(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("\tx", None, cx);
        editor.update(cx, |editor, _| {
            editor
                .doc
                .set_selections(Selections::single(Selection::cursor(1)));
        });
        let position = editor.read_with(cx, |editor, _| editor.cursor_position());
        editor.update_in(cx, |editor, _, cx| editor.go_to_line(1, Some(2), cx));
        let head = editor.read_with(cx, |editor, _| editor.doc.selections().primary().head);
        assert_eq!((position, head), ((1, 2), 1));
    }

    #[gpui::test]
    fn a_click_below_the_last_line_should_land_on_it_at_that_column(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("abc", None, cx);
        cx.run_until_parked();
        let geometry = editor.read_with(cx, |editor, _| editor.geometry.unwrap());
        let end = editor.read_with(cx, |editor, _| editor.point_of(3).unwrap());
        let below = point(
            geometry.text_left + px(1.),
            end.y + geometry.line_height + geometry.line_height,
        );
        cx.simulate_click(below, Modifiers::none());
        let head = editor.read_with(cx, |editor, _| editor.doc.selections().primary().head);
        assert_eq!(head, 0);
    }

    #[gpui::test]
    fn shift_click_should_extend_from_the_newest_cursor(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("aaaa\nbbbb\n", None, cx);
        cx.run_until_parked();
        let (first, second, third) = editor.read_with(cx, |editor, _| {
            (
                editor.point_of(1).unwrap(),
                editor.point_of(7).unwrap(),
                editor.point_of(3).unwrap(),
            )
        });
        let lh = editor.read_with(cx, |editor, _| editor.geometry.unwrap().line_height);
        let inside = |p: Point<Pixels>| point(p.x + px(1.), p.y + lh / 2.);
        cx.simulate_click(inside(first), Modifiers::none());
        cx.simulate_click(inside(second), Modifiers::alt());
        cx.simulate_click(inside(third), Modifiers::shift());
        let selection = editor.read_with(cx, |editor, _| *editor.doc.selections().primary());
        assert_eq!((selection.anchor, selection.head), (7, 3));
    }

    #[gpui::test]
    fn losing_focus_should_end_any_drag_including_the_scrollbar(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("x\n", None, cx);
        editor.update(cx, |editor, cx| {
            editor.drag = Some(Drag {
                anchor: 0,
                mode: DragMode::Char,
                adding: false,
            });
            editor.scrollbar_drag = Some(px(4.));
            editor.hover_task = Some(Task::ready(()));
            editor.blurred(cx);
        });
        let dragging = editor.read_with(cx, |editor, _| {
            (
                editor.drag.is_some(),
                editor.scrollbar_drag.is_some(),
                editor.hover_task.is_some(),
            )
        });
        assert_eq!(dragging, (false, false, false));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-editor-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An editor on `path`, read from disk as the workspace opens a file.
    fn editor_on<'a>(
        path: &Path,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Editor>, &'a mut VisualTestContext) {
        let loaded = files::load_file(path).unwrap();
        let (editor, cx) = editor_with(&loaded.text, path.to_str(), cx);
        editor.update(cx, |editor, _| {
            editor.stamp = Some(loaded.stamp);
            editor.set_target(loaded.target);
        });
        (editor, cx)
    }

    #[gpui::test]
    fn deleted_file_should_make_tab_dirty(cx: &mut TestAppContext) {
        let path = scratch("deleted").join("a.txt");
        std::fs::write(&path, "x\n").unwrap();
        let (editor, cx) = editor_on(&path, cx);
        std::fs::remove_file(&path).unwrap();
        let (state, title, dirty) = editor.update(cx, |editor, cx| {
            (editor.check_disk(cx), editor.title(), editor.is_dirty())
        });
        let saved = editor.update(cx, Editor::save);
        let after = editor.read_with(cx, |editor, _| (editor.title(), editor.is_dirty()));
        assert_eq!(
            (state, title.as_ref(), dirty, saved, after),
            (
                DiskState::Missing,
                "a.txt (deleted)",
                true,
                Ok(()),
                ("a.txt".into(), false)
            )
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x\n");
    }

    #[gpui::test]
    fn a_chmod_should_not_count_as_a_change_on_disk(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("chmod").join("a.txt");
        std::fs::write(&path, "x\n").unwrap();
        let (editor, cx) = editor_on(&path, cx);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let changed = editor.read_with(cx, |editor, _| editor.changed_on_disk());
        assert!(!changed);
    }

    #[gpui::test]
    fn failed_save_as_should_keep_old_path(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("save-as");
        let old = dir.join("a.txt");
        std::fs::write(&old, "x\n").unwrap();
        let locked = dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (editor, cx) = editor_on(&old, cx);
        let (saved, path, changed) = editor.update(cx, |editor, cx| {
            let saved = editor.save_as(locked.join("b.rs"), None, cx);
            (saved, editor.path.clone(), editor.changed_on_disk())
        });
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(saved.is_err());
        assert_eq!((path, changed), (Some(old), false));
    }

    #[gpui::test]
    fn a_symlink_changed_since_reading_should_refuse_the_save(cx: &mut TestAppContext) {
        let dir = scratch("symlink");
        let (a, b, link) = (dir.join("a"), dir.join("b"), dir.join("link"));
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&b, "b\n").unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let (editor, cx) = editor_on(&link, cx);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&b, &link).unwrap();
        let saved = editor.update(cx, Editor::save);
        assert!(saved.is_err_and(|err| err.contains("now leads to")));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b\n");
    }

    #[gpui::test]
    fn saving_a_file_whose_symlink_was_deleted_should_make_it_again(cx: &mut TestAppContext) {
        let dir = scratch("symlink-deleted");
        let (a, link) = (dir.join("a"), dir.join("link"));
        std::fs::write(&a, "a\n").unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let (editor, cx) = editor_on(&link, cx);
        std::fs::remove_file(&link).unwrap();
        cx.simulate_input("x");
        let state = editor.update(cx, Editor::check_disk);
        let saved = editor.update(cx, Editor::save);
        assert_eq!((state, saved), (DiskState::Missing, Ok(())));
        assert_eq!(
            (
                std::fs::read_to_string(&link).unwrap(),
                std::fs::read_to_string(&a).unwrap()
            ),
            ("xa\n".to_owned(), "a\n".to_owned())
        );
    }

    #[gpui::test]
    fn a_reload_read_before_an_edit_should_not_be_applied(cx: &mut TestAppContext) {
        let path = scratch("reload").join("a.txt");
        std::fs::write(&path, "one\n").unwrap();
        let (editor, cx) = editor_on(&path, cx);
        let stale = editor.read_with(cx, |editor, _| editor.reload_token());
        std::fs::write(&path, "two\n").unwrap();
        cx.simulate_input("x");
        let took_stale = editor.update(cx, |editor, cx| {
            editor.apply_reload(files::load_file(&path).unwrap(), stale, cx)
        });
        let fresh = editor.read_with(cx, |editor, _| editor.reload_token());
        let took_fresh = editor.update(cx, |editor, cx| {
            editor.apply_reload(files::load_file(&path).unwrap(), fresh, cx)
        });
        assert_eq!(
            (took_stale, took_fresh, text(&editor, cx)),
            (false, true, "two\n".to_owned())
        );
    }

    #[gpui::test]
    fn a_disk_check_overtaken_by_a_save_should_be_dropped(cx: &mut TestAppContext) {
        let path = scratch("check-then-save").join("a.txt");
        std::fs::write(&path, "one\n").unwrap();
        let (editor, cx) = editor_on(&path, cx);
        let check = editor.read_with(cx, |editor, _| editor.disk_check().unwrap());
        std::fs::remove_file(&path).unwrap();
        let report = check.run();
        // Saved before the check (which found the file gone) is applied: it writes it again.
        let saved = editor.update(cx, Editor::save);
        let outcome = editor.update(cx, |editor, cx| editor.apply_disk_check(report, cx));
        let after = editor.read_with(cx, |editor, _| (editor.title(), editor.is_dirty()));
        assert_eq!(
            (saved, outcome, after),
            (Ok(()), DiskOutcome::Stale, ("a.txt".into(), false))
        );
    }

    #[gpui::test]
    fn a_change_on_disk_found_while_composing_should_be_looked_at_again_after(
        cx: &mut TestAppContext,
    ) {
        let path = scratch("check-while-composing").join("a.txt");
        std::fs::write(&path, "one\n").unwrap();
        let (editor, cx) = editor_on(&path, cx);
        let owed = count_events(&editor, |event| *event == EditorEvent::DiskCheckOwed, cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "zh", None, window, cx);
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "two\n").unwrap();
        let check = editor.read_with(cx, |editor, _| editor.disk_check().unwrap());
        let outcome = editor.update(cx, |editor, cx| editor.apply_disk_check(check.run(), cx));
        let during = owed.get();
        // The IME cancels: the preedit goes, leaving the text as it was read.
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "", None, window, cx);
        });
        let state = editor.update(cx, Editor::check_disk);
        assert_eq!(
            (outcome, during, owed.get(), state, text(&editor, cx)),
            (
                DiskOutcome::Stale,
                0,
                1,
                DiskState::Changed,
                "two\n".to_owned()
            )
        );
    }

    #[gpui::test]
    fn mixed_line_endings_should_be_told_once(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("a\r\nb\nc\r\n", Some("a.txt"), cx);
        let notices = editor.update(cx, |editor, _| (editor.open_notice(), editor.open_notice()));
        assert_eq!(
            notices,
            (
                Some("a.txt had mixed line endings; they are shown as line breaks and will be saved as CRLF.".to_owned()),
                None
            )
        );
    }

    /// Counts the editor's events of `kind`.
    fn count_events(
        editor: &Entity<Editor>,
        kind: fn(&EditorEvent) -> bool,
        cx: &mut VisualTestContext,
    ) -> std::rc::Rc<std::cell::Cell<usize>> {
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = count.clone();
        cx.update(|_, cx| {
            cx.subscribe(editor, move |_, event: &EditorEvent, _| {
                if kind(event) {
                    counter.set(counter.get() + 1);
                }
            })
            .detach();
        });
        count
    }

    #[gpui::test]
    fn typing_should_tell_the_title_changed_only_when_it_did(cx: &mut TestAppContext) {
        let (editor, cx) = editor_with("", Some("a.txt"), cx);
        let titles = count_events(&editor, |event| *event == EditorEvent::TitleChanged, cx);
        cx.simulate_input("abc");
        assert_eq!(titles.get(), 1);
    }

    #[gpui::test]
    fn right_and_control_click_should_move_the_caret_outside_the_selection(
        cx: &mut TestAppContext,
    ) {
        let (editor, cx) = editor_with("aaaa\nbbbb\n", None, cx);
        cx.run_until_parked();
        let menus = count_events(
            &editor,
            |event| matches!(event, EditorEvent::ContextMenu { .. }),
            cx,
        );
        let (inside, outside) = editor.update(cx, |editor, _| {
            editor
                .doc
                .set_selections(Selections::single(Selection::new(0, 3)));
            let lh = editor.geometry.unwrap().line_height;
            let at = |p: Point<Pixels>| point(p.x + px(1.), p.y + lh / 2.);
            (
                at(editor.point_of(1).unwrap()),
                at(editor.point_of(7).unwrap()),
            )
        });
        let right = |position| MouseDownEvent {
            button: MouseButton::Right,
            position,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        };
        cx.simulate_event(right(inside));
        let kept = editor.read_with(cx, |editor, _| editor.doc.selections().primary().range());
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            modifiers: Modifiers::control(),
            ..right(outside)
        });
        let moved = editor.read_with(cx, |editor, _| editor.doc.selections().primary().range());
        assert_eq!((kept, moved, menus.get()), (0..3, 7..7, 2));
    }

    #[gpui::test]
    fn dragging_below_the_editor_should_select_and_scroll_past_the_last_visible_line(
        cx: &mut TestAppContext,
    ) {
        let text = "line\n".repeat(500);
        let (editor, cx) = editor_with(&text, None, cx);
        cx.run_until_parked();
        let (start, geometry) = editor.read_with(cx, |editor, _| {
            (editor.point_of(0).unwrap(), editor.geometry.unwrap())
        });
        let start = point(start.x + px(1.), start.y + geometry.line_height / 2.);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        let below = point(
            start.x,
            geometry.bounds.bottom() + geometry.line_height * 4.,
        );
        cx.simulate_mouse_move(below, MouseButton::Left, Modifiers::none());
        let line = |editor: &Entity<Editor>, cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                let rope = editor.doc.rope();
                rope.char_to_line(editor.doc.selections().primary().head)
            })
        };
        let first = line(&editor, cx);
        cx.executor().advance_clock(AUTOSCROLL_INTERVAL * 20);
        cx.run_until_parked();
        let later = line(&editor, cx);
        cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::none());
        let (dragging, scrolling, scroll_top) = editor.read_with(cx, |editor, _| {
            (
                editor.dragging(),
                editor.autoscroll.is_some(),
                editor.scroll_top,
            )
        });
        let visible = geometry.visible_lines;
        assert!(first + 2 >= visible, "{first} of {visible}");
        assert!(later > first + 5, "{later} after {first}");
        assert!(scroll_top > 5.);
        assert_eq!((dragging, scrolling), (false, false));
    }
}
