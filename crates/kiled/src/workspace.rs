//! The window: the explorer sidebar, the open editors as tabs, the status bar, Quick Open,
//! and every window-level action — opening, saving and closing files, switching editors,
//! going back and forward (DESIGN.md §7). It also shows the right-click menus: a tab's,
//! an explorer entry's and the editor's (DESIGN.md §7).
//!
//! Nothing unsaved is ever dropped without asking: closing an editor, opening another
//! folder and quitting all ask first, and a file changed on disk since it was read is only
//! overwritten when the user says so.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, AnyView, AnyWindowHandle, App, AsyncWindowContext, ClickEvent, ClipboardItem,
    Context, Entity, EntityId, ExternalPaths, FocusHandle, Focusable, Hsla, KeyBinding,
    MouseButton, MouseDownEvent, MouseMoveEvent, PathPromptOptions, Pixels, Point, PromptLevel,
    ScrollHandle, SharedString, Stateful, StyleRefinement, Subscription, Task, WeakEntity, Window,
    actions, anchored, div, prelude::*, px,
};
use kiled_core::{
    document::{AnchorId, LONG_LINE},
    files::{self, abbreviate_home},
};

use crate::{
    config,
    editor::{BLINK_INTERVAL, DiskCheck, DiskOutcome, DiskReport, Editor, EditorEvent},
    file_tree::{self, FileTree, TreeEvent},
    keymap::{self, Command},
    lsp::{Lsp, LspEvent},
    picker::{Files, Picker, PickerEvent},
    session::{SavedFile, SavedWindow, Session, Store},
    settings::Settings,
    theme::Theme,
    update,
};

actions!(
    workspace,
    [
        NewFile,
        Open,
        Save,
        SaveAs,
        SaveAll,
        RevertFile,
        RevealInFinder,
        CopyPath,
        CopyRelativePath,
        CloseEditor,
        CloseAllEditors,
        CloseOtherEditors,
        CloseEditorsToRight,
        CloseSavedEditors,
        ReopenClosedEditor,
        NextEditor,
        PreviousEditor,
        OpenEditor1,
        OpenEditor2,
        OpenEditor3,
        OpenEditor4,
        OpenEditor5,
        OpenEditor6,
        OpenEditor7,
        OpenEditor8,
        OpenEditor9,
        QuickOpen,
        CommandPalette,
        GoToLine,
        GoBack,
        GoForward,
        ToggleSidebar,
        FocusExplorer,
        ZoomIn,
        ZoomOut,
        ResetZoom,
        RestartLanguageServer,
        DismissContextMenu,
        SelectNextMenuItem,
        SelectPreviousMenuItem,
        ConfirmMenuItem,
    ]
);

const SIDEBAR_WIDTH: f32 = 240.;
/// The top bar, under the traffic lights: the sidebar's title strip and the tabs.
pub const TOP_BAR: f32 = 38.;
const STATUS_BAR: f32 = 24.;
/// Room for the traffic lights when the sidebar is hidden.
const TRAFFIC_LIGHTS: f32 = 78.;
/// While anything changes, the session is saved at most this often.
const SAVE_INTERVAL: Duration = Duration::from_secs(2);
/// Quick Open lists at most this many files of a folder.
const PROJECT_FILE_LIMIT: usize = 200_000;
/// The folder is listed again when the window comes back, at most this often.
const RESCAN_INTERVAL: Duration = Duration::from_secs(10);
/// Files opened lately that Quick Open lists first.
const RECENT_LIMIT: usize = 30;
/// Places Back keeps; the oldest goes first. Each holds an anchor its editor maps
/// through every edit.
const BACK_LIMIT: usize = 100;

/// The menu's width; rows are 24 px tall with 1 px of padding around the box.
/// Notices shown at once; an older one gives way to a newer.
const MAX_NOTICES: usize = 5;
/// How long an info notice stays before it goes by itself.
const INFO_NOTICE_LIFETIME: Duration = Duration::from_secs(8);
const MENU_WIDTH: f32 = 220.;
const MENU_ROW_HEIGHT: f32 = 24.;

/// The right-click menu's keys; fixed, and live only while it is open: ↑/↓ move the
/// highlight over the enabled rows, Enter runs the highlighted one, Escape closes it.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("ContextMenu");
    vec![
        KeyBinding::new("escape", DismissContextMenu, cx),
        KeyBinding::new("down", SelectNextMenuItem, cx),
        KeyBinding::new("up", SelectPreviousMenuItem, cx),
        KeyBinding::new("enter", ConfirmMenuItem, cx),
    ]
}

/// One row of a context menu.
enum MenuItem {
    /// An action; a click runs it (when enabled) and closes the menu.
    Action {
        label: &'static str,
        enabled: bool,
        action: MenuAction,
    },
    /// A grey rule between groups.
    Separator,
}

/// What a context-menu row does.
#[derive(Clone)]
enum MenuAction {
    /// Tab actions; each names the tab the menu was opened on, by id: an index would name
    /// another tab once one closed while the menu was open.
    CloseTab(EntityId),
    CloseOtherTabs(EntityId),
    CloseTabsToRight(EntityId),
    CloseSavedTabs(EntityId),
    CloseAllTabs,
    /// File actions; the path the menu was opened on.
    CopyPath(PathBuf),
    CopyRelativePath(PathBuf),
    RevealInFinder(PathBuf),
    OpenFile(PathBuf),
    NewFileIn(PathBuf),
    NewFolderIn(PathBuf),
    ToggleFolder(PathBuf),
    Rename(PathBuf),
    Trash(PathBuf),
    /// Editor actions, run on the focused editor.
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// An open right-click menu: where it is, what it offers, and the row the keys or the
/// pointer last picked (an enabled action's index in `items`).
struct ContextMenu {
    position: Point<Pixels>,
    items: Vec<MenuItem>,
    highlighted: Option<usize>,
}

impl ContextMenu {
    /// The next enabled row after the highlighted one (`forward`) or before it, wrapping
    /// around as a macOS menu does; from none, the first or the last.
    fn step(&self, forward: bool) -> Option<usize> {
        let count = self.items.len();
        let enabled =
            |index: &usize| matches!(self.items[*index], MenuItem::Action { enabled: true, .. });
        let order: Vec<usize> = match (self.highlighted, forward) {
            (None, true) => (0..count).collect(),
            (None, false) => (0..count).rev().collect(),
            (Some(at), true) => (at + 1..count).chain(0..=at).collect(),
            (Some(at), false) => (0..at).rev().chain((at..count).rev()).collect(),
        };
        order.into_iter().find(enabled)
    }
}

/// The menu's colors, copied out of the theme so the rows can be built freely.
#[derive(Clone, Copy)]
struct MenuColors {
    bg: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    selected: Hsla,
}

impl MenuColors {
    fn of(theme: &Theme) -> Self {
        Self {
            bg: theme.popover_bg,
            border: theme.divider,
            text: theme.chrome_text,
            muted: theme.muted,
            selected: theme.selected,
        }
    }
}

/// Where asking about unsaved changes stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unsaved {
    /// Nothing is being asked.
    Idle,
    /// The prompt is up (or its saves are running); another close or quit is turned away
    /// instead of asking twice.
    Asking,
    /// Dealt with for the whole window: it may close, and the app may quit.
    Departed,
}

/// What a launch opens.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub folder: Option<PathBuf>,
    pub files: Vec<SavedFile>,
    pub active: usize,
    pub sidebar: bool,
}

/// A place Back and Forward return to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Location {
    path: PathBuf,
    /// Where it was when filed, or when its tab closed.
    offset: usize,
    /// While its tab is open: the editor, and an anchor in its text that edits made since
    /// (above it, say) carry along. Released when the location is dropped.
    anchor: Option<(EntityId, AnchorId)>,
}

/// Where listing the folder's files for Quick Open stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listing {
    /// Not since the folder was set.
    Never,
    /// Under way, since then; `again`: another was asked for meanwhile, to start when this
    /// one ends.
    Running { at: Instant, again: bool },
    /// Finished; it started then.
    Done(Instant),
}

/// Which tabs a disk check looks at.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DiskScope {
    All,
    Only(Vec<EntityId>),
}

impl DiskScope {
    /// One check covering both.
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Only(mut one), Self::Only(other)) => {
                one.extend(other);
                Self::Only(one)
            }
            _ => Self::All,
        }
    }

    fn covers(&self, editor: EntityId) -> bool {
        match self {
            Self::All => true,
            Self::Only(editors) => editors.contains(&editor),
        }
    }
}

/// What the window's frame shows, set again only when it changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TitleBar {
    title: SharedString,
    /// macOS's edited mark: a tab has unsaved changes.
    edited: bool,
}

/// How much a notice matters: an info one goes away by itself, the others stay until
/// dismissed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Info,
    Warning,
    Error,
}

/// A message to the user, over the bottom right of the editor.
#[derive(Clone, Debug)]
struct Notice {
    /// Tells this notice from a later one with the same text, for its expiry.
    id: u64,
    text: SharedString,
    level: Level,
    /// Reported by the config files: applying them again replaces it.
    config: bool,
}

/// Theme colors copied out so `cx` stays free for listeners while rendering.
#[derive(Clone, Copy)]
struct Chrome {
    editor_bg: Hsla,
    sidebar_bg: Hsla,
    bar_bg: Hsla,
    tab_bg: Hsla,
    tab_hover_bg: Hsla,
    text: Hsla,
    muted: Hsla,
    hover: Hsla,
    accent: Hsla,
    failure: Hsla,
    warning: Hsla,
    divider: Hsla,
    banner: Hsla,
}

impl Chrome {
    fn of(theme: &Theme) -> Self {
        Self {
            editor_bg: theme.editor_bg,
            sidebar_bg: theme.sidebar_bg,
            bar_bg: theme.chrome_bg,
            tab_bg: theme.tab_bg,
            tab_hover_bg: theme.tab_hover_bg,
            text: theme.chrome_text,
            muted: theme.muted,
            hover: theme.hover,
            accent: theme.accent,
            failure: theme.failure,
            warning: theme.warning,
            divider: theme.divider,
            banner: theme.banner_bg,
        }
    }
}

pub struct Workspace {
    focus_handle: FocusHandle,
    folder: Option<PathBuf>,
    tree: Entity<FileTree>,
    lsp: Entity<Lsp>,
    editors: Vec<Entity<Editor>>,
    active: Option<usize>,
    /// The tab strip's scroll, to bring the active tab into view.
    tab_scroll: ScrollHandle,
    /// Files of closed editors, the latest last, for Reopen Closed Editor.
    closed: Vec<PathBuf>,
    picker: Option<Entity<Picker>>,
    /// The folder's files for Quick Open, relative to it.
    project_files: Arc<Vec<PathBuf>>,
    files_task: Option<Task<()>>,
    listing: Listing,
    /// Walks started, to show that a rescan asked for during one waits for it.
    #[cfg(test)]
    walks: usize,
    /// The open files' look at the disk on activation ([`Self::check_disk`]).
    disk_task: Option<Task<()>>,
    /// A disk check is under way.
    disk_running: bool,
    /// One asked for while another ran: it starts when that one ends.
    disk_again: Option<DiskScope>,
    /// Disk checks finished, to show that one asked for during another waits for it.
    #[cfg(test)]
    disk_checks: usize,
    /// Files opened lately, the latest first, for Quick Open.
    recent: Vec<PathBuf>,
    sidebar: bool,
    /// The oldest first, at most [`MAX_NOTICES`].
    notices: Vec<Notice>,
    next_notice: u64,
    config: config::Stamp,
    back: Vec<Location>,
    forward: Vec<Location>,
    next_untitled: u32,
    store: Option<Store>,
    save_task: Option<Task<()>>,
    frame: Option<SavedWindow>,
    titlebar: TitleBar,
    /// Font size from the config file, for Reset Zoom.
    base_font_size: f32,
    blink: Option<Task<()>>,
    /// Where asking about unsaved changes stands.
    unsaved: Unsaved,
    /// The first frame's time after launch was logged.
    drawn: bool,
    editor_subscriptions: HashMap<EntityId, Subscription>,
    _subscriptions: Vec<Subscription>,
    /// The open right-click menu, if any.
    context_menu: Option<ContextMenu>,
    /// The menu takes focus while it is open, so Escape closes it.
    context_menu_focus: FocusHandle,
    /// What had focus before the menu opened, to give it back on close.
    context_menu_prev_focus: Option<FocusHandle>,
    /// What had focus before the picker opened, to give it back on Escape.
    picker_prev_focus: Option<FocusHandle>,
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Workspace {
    #[expect(
        clippy::too_many_lines,
        reason = "the window's state field by field, and what it watches"
    )]
    pub fn new(
        launch: Launch,
        store: Option<Store>,
        notices: Vec<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let lsp = cx.new(Lsp::new);
        let tree = cx.new(FileTree::new);
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.should_close_window(window, cx))
                .unwrap_or(true)
        });
        let subscriptions = vec![
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.on_activated(window, cx);
                }
                this.sync_blink(window, cx);
            }),
            // A logout or restart ends the app without the Quit flow.
            cx.on_app_quit(|this, cx| {
                this.save_now(cx);
                this.lsp.read(cx).terminate_all();
                async {}
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                this.frame = Some(SavedWindow::of(window.window_bounds()));
                this.schedule_save(cx);
            }),
            cx.observe(&lsp, |_, _, cx| cx.notify()),
            cx.subscribe_in(&lsp, window, |this, _, event: &LspEvent, _, cx| {
                let LspEvent::Message(message) = event;
                // Servers only get to show errors and warnings.
                this.push_notice(message.clone(), Level::Warning, cx);
            }),
            cx.subscribe_in(&tree, window, Self::on_tree_event),
            // Escape clears the info notices besides whatever else it does (closing the find
            // bar, collapsing cursors): watched rather than bound, so it isn't taken from
            // those. Warnings and errors stay until their × is clicked: an Escape meant for
            // the find bar mustn't wipe a failed save unread.
            cx.observe_keystrokes({
                let own = window.window_handle();
                move |this, event, window, cx| {
                    if window.window_handle() == own
                        && event.keystroke.key == "escape"
                        && !event.keystroke.modifiers.modified()
                        && this
                            .notices
                            .iter()
                            .any(|notice| notice.level == Level::Info)
                    {
                        this.notices.retain(|notice| notice.level != Level::Info);
                        cx.notify();
                    }
                }
            }),
        ];
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            folder: None,
            tree,
            lsp,
            editors: Vec::new(),
            active: None,
            closed: Vec::new(),
            picker: None,
            project_files: Arc::new(Vec::new()),
            files_task: None,
            listing: Listing::Never,
            #[cfg(test)]
            walks: 0,
            disk_task: None,
            disk_running: false,
            disk_again: None,
            #[cfg(test)]
            disk_checks: 0,
            recent: Vec::new(),
            sidebar: launch.sidebar,
            notices: Vec::new(),
            next_notice: 0,
            config: config::stamp(),
            back: Vec::new(),
            forward: Vec::new(),
            next_untitled: 1,
            store: None,
            save_task: None,
            frame: Some(SavedWindow::of(window.window_bounds())),
            titlebar: TitleBar::default(),
            base_font_size: f32::from(cx.global::<Settings>().font_size),
            blink: None,
            unsaved: Unsaved::Idle,
            drawn: false,
            editor_subscriptions: HashMap::new(),
            _subscriptions: subscriptions,
            context_menu: None,
            context_menu_focus: cx.focus_handle(),
            context_menu_prev_focus: None,
            picker_prev_focus: None,
            tab_scroll: ScrollHandle::new(),
        };
        this.show_launch_notices(notices, cx);
        if let Some(folder) = launch.folder {
            this.set_folder(Some(folder), cx);
        }
        for file in &launch.files {
            if let Some(editor) = this.open_path(&file.path, false, window, cx) {
                editor.update(cx, |editor, cx| {
                    // Back where it was left: not a jump to go back from.
                    editor.place_at_line(file.line.max(1), Some(file.column.max(1)), cx);
                });
            }
        }
        if this.editors.is_empty() {
            window.focus(&this.focus_handle);
        } else {
            this.activate(launch.active.min(this.editors.len() - 1), window, cx);
        }
        // Set only now, so opening the last session doesn't save it over itself half-done.
        this.store = store;
        this.sync_blink(window, cx);
        this
    }

    // ── folders and files ─────────────────────────────────────────────────────────────

    fn set_folder(&mut self, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        self.folder.clone_from(&folder);
        self.tree.update(cx, |tree, cx| tree.set_root(folder, cx));
        self.project_files = Arc::new(Vec::new());
        self.request_scan(true, cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Lists the folder's files for Quick Open, off the main thread, unless that was done
    /// lately.
    fn scan_project(&mut self, cx: &mut Context<Self>) {
        self.request_scan(false, cx);
    }

    /// Lists the folder's files, at once if `force`. One walk runs at a time: a big folder
    /// takes a while, and walks started on top of each other (the window activated twice,
    /// files created in a row) would all do the same work. One asked for while another
    /// runs is queued, at most one, and starts when the running one ends.
    fn request_scan(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        match &mut self.listing {
            Listing::Running { at, again } => {
                if force || at.elapsed() >= RESCAN_INTERVAL {
                    *again = true;
                }
                return;
            }
            Listing::Done(at) if !force && at.elapsed() < RESCAN_INTERVAL => return,
            Listing::Done(_) | Listing::Never => {}
        }
        let now = Instant::now();
        self.listing = Listing::Running {
            at: now,
            again: false,
        };
        #[cfg(test)]
        {
            self.walks += 1;
        }
        let walked = root.clone();
        let scan =
            cx.background_spawn(async move { files::list_project(&walked, PROJECT_FILE_LIMIT) });
        self.files_task = Some(cx.spawn(async move |this, cx| {
            let files = scan.await;
            let _ = this.update(cx, |this, cx| {
                let again = matches!(this.listing, Listing::Running { again: true, .. });
                this.listing = Listing::Done(now);
                // The folder changed while it was walked: what was found is another's.
                if this.folder.as_ref() == Some(&root) && *this.project_files != files {
                    this.project_files = Arc::new(files);
                }
                if again {
                    this.request_scan(true, cx);
                }
                this.feed_picker(cx);
            });
        }));
    }

    /// The tree and Quick Open's listing again, at once: something on disk just changed
    /// here, so the rescan throttle (for changes elsewhere) doesn't apply.
    fn refresh_files(&mut self, cx: &mut Context<Self>) {
        self.tree.update(cx, FileTree::refresh);
        self.request_scan(true, cx);
    }

    // ── explorer file management ──────────────────────────────────────────────────────

    fn create_entry(
        &mut self,
        dir: &Path,
        name: &str,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let created = if is_dir {
            files::create_dir(dir, name)
        } else {
            files::create_file(dir, name)
        };
        let path = match created {
            Ok(path) => path,
            Err(err) => {
                self.push_notice(format!("Can't create {name}: {err}."), Level::Error, cx);
                return;
            }
        };
        self.refresh_files(cx);
        if is_dir {
            self.tree.update(cx, |tree, cx| tree.expand(&path, cx));
        } else {
            self.open_path(&path, true, window, cx);
        }
    }

    fn rename_entry(&mut self, from: &Path, name: &str, cx: &mut Context<Self>) {
        let to = match files::rename_entry(from, name) {
            Ok(to) => to,
            Err(err) => {
                let old = files::display_name(from);
                self.push_notice(
                    format!("Can't rename {old} to {name}: {err}."),
                    Level::Error,
                    cx,
                );
                return;
            }
        };
        // Every editor on the renamed file, or in the renamed folder, follows it.
        let folder = self.folder.clone();
        for editor in self.editors.clone() {
            let moved = editor
                .read(cx)
                .path()
                .and_then(|path| remapped(path, from, &to));
            if let Some(path) = moved {
                editor.update(cx, |editor, cx| {
                    editor.moved_to(path, folder.as_deref(), cx);
                });
            }
        }
        for path in self.recent.iter_mut().chain(&mut self.closed) {
            if let Some(moved) = remapped(path, from, &to) {
                *path = moved;
            }
        }
        for location in self.back.iter_mut().chain(&mut self.forward) {
            if let Some(moved) = remapped(&location.path, from, &to) {
                location.path = moved;
            }
        }
        self.refresh_files(cx);
        let active = self
            .active_editor()
            .and_then(|editor| editor.read(cx).path().map(Path::to_owned));
        self.tree
            .update(cx, |tree, cx| tree.reveal(active.as_deref(), cx));
        self.schedule_save(cx);
        cx.notify();
    }

    fn trash_entry(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let dirty = self.editors.iter().find_map(|editor| {
            let editor = editor.read(cx);
            let affected = editor.path().is_some_and(|open| open.starts_with(&path));
            (affected && editor.is_dirty()).then(|| editor.title())
        });
        if let Some(title) = dirty {
            self.push_notice(
                format!("{title} has unsaved changes. Save or close it first."),
                Level::Warning,
                cx,
            );
            return;
        }
        let name = files::display_name(&path);
        let message = format!("Move {name} to the Trash?");
        let detail = "It stays in the Trash until you empty it, and Finder can put it back.";
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some(detail),
            &["Move to Trash", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                // Asked again: an editor may have been dirtied while the prompt was up.
                let dirty = this.editors.iter().any(|editor| {
                    let editor = editor.read(cx);
                    editor.is_dirty() && editor.path().is_some_and(|open| open.starts_with(&path))
                });
                if dirty {
                    this.push_notice(
                        format!(
                            "Can't move {name} to the Trash: an open file has unsaved changes. Save or close that file first."
                        ),
                        Level::Warning,
                        cx,
                    );
                    return;
                }
                if let Err(err) = files::move_to_trash(&path) {
                    this.push_notice(
                        format!("Can't move {name} to the Trash: {err}."),
                        Level::Error,
                        cx,
                    );
                    return;
                }
                // From the back, so removing one doesn't shift the next one's index.
                let mut indices: Vec<usize> = this
                    .editors
                    .iter()
                    .enumerate()
                    .filter(|(_, editor)| {
                        editor
                            .read(cx)
                            .path()
                            .is_some_and(|open| open.starts_with(&path))
                    })
                    .map(|(index, _)| index)
                    .collect();
                indices.sort_unstable_by(|a, b| b.cmp(a));
                for index in indices {
                    this.remove_editor(index, window, cx);
                }
                // `remove_editor` files what it closed under Reopen Closed Editor; a
                // trashed path doesn't belong there, nor in the other histories.
                this.recent.retain(|recent| !recent.starts_with(&path));
                this.closed.retain(|closed| !closed.starts_with(&path));
                // Their editors were closed just now, and the anchors went with them.
                this.back
                    .retain(|location| !location.path.starts_with(&path));
                this.forward
                    .retain(|location| !location.path.starts_with(&path));
                this.refresh_files(cx);
                this.schedule_save(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens `path` in an editor, or activates the one it is already in.
    pub fn open_path(
        &mut self,
        path: &Path,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Editor>> {
        if let Some(index) = self.editor_for(path, cx) {
            if activate {
                self.activate(index, window, cx);
            }
            return self.editors.get(index).cloned();
        }
        let loaded = match files::load_file(path) {
            Ok(loaded) => loaded,
            Err(err) => {
                let name = files::display_name(path);
                self.push_notice(format!("Can't open {name}: {err}."), Level::Error, cx);
                return None;
            }
        };
        let lsp = self.lsp.clone();
        let path = path.to_owned();
        let files::Loaded {
            text,
            stamp,
            target,
        } = loaded;
        let editor = cx.new(|cx| Editor::new(Some(path), &text, Some(stamp), 0, lsp, window, cx));
        let folder = self.folder.clone();
        // Where its symlinks led as read: the first save refuses to follow a link changed
        // meanwhile, as later ones do.
        let (notice, long_lines, name) = editor.update(cx, |editor, cx| {
            editor.set_target(target);
            editor.attach_server(folder.as_deref(), cx);
            (
                editor.open_notice(),
                // Only a file that would be highlighted loses something.
                editor.language().is_some() && editor.document().has_long_lines(),
                file_name_of(editor),
            )
        });
        if let Some(notice) = notice {
            self.push_notice(notice, Level::Warning, cx);
        }
        if long_lines {
            self.push_notice(
                format!(
                    "Syntax highlighting is off: {name} has a line over {} characters.",
                    group_thousands(LONG_LINE)
                ),
                Level::Info,
                cx,
            );
        }
        let index = self.insert_editor(editor.clone(), window, cx);
        if activate {
            self.activate(index, window, cx);
        }
        Some(editor)
    }

    /// The tab `path` is open in, however it is spelled: through a symlink, with `..`, in
    /// another letter case on a case-insensitive disk.
    fn editor_for(&self, path: &Path, cx: &App) -> Option<usize> {
        self.editor_for_except(path, None, cx)
    }

    /// `editor_for`, leaving out the editor `except` (the one being saved under `path`).
    fn editor_for_except(&self, path: &Path, except: Option<EntityId>, cx: &App) -> Option<usize> {
        let others = || {
            self.editors
                .iter()
                .enumerate()
                .filter(move |(_, editor)| Some(editor.entity_id()) != except)
        };
        // The literal match first: it needs no disk access, and is the common case.
        if let Some((index, _)) = others().find(|(_, editor)| editor.read(cx).path() == Some(path))
        {
            return Some(index);
        }
        let identity = FileIdentity::of(path);
        others()
            .find(|(_, editor)| {
                editor
                    .read(cx)
                    .path()
                    .is_some_and(|open| FileIdentity::of(open) == identity && identity.is_known())
            })
            .map(|(index, _)| index)
    }

    /// Puts an editor after the active one and listens to it.
    fn insert_editor(
        &mut self,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let subscription = cx.subscribe_in(&editor, window, Self::on_editor_event);
        self.editor_subscriptions
            .insert(editor.entity_id(), subscription);
        // Opened but not yet in front (the last session's files): the least recent.
        if let Some(path) = editor.read(cx).path()
            && !self.recent.iter().any(|recent| recent == path)
        {
            self.recent.push(path.to_owned());
        }
        let index = self.active.map_or(self.editors.len(), |active| active + 1);
        self.editors.insert(index, editor);
        if let Some(active) = self.active
            && active >= index
        {
            self.active = Some(active + 1);
        }
        cx.notify();
        index
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editors.get(index).cloned() else {
            return;
        };
        self.active = Some(index);
        // ⌃Tab, ⌃1–9, Quick Open: a tab off the strip's edge scrolls into view.
        self.tab_scroll.scroll_to_item(index);
        let path = editor.read(cx).path().map(Path::to_owned);
        if let Some(path) = &path {
            self.recent.retain(|recent| recent != path);
            self.recent.insert(0, path.clone());
            self.recent.truncate(RECENT_LIMIT);
        }
        self.tree
            .update(cx, |tree, cx| tree.reveal(path.as_deref(), cx));
        window.focus(&editor.focus_handle(cx));
        editor.update(cx, Editor::show_cursor);
        self.schedule_save(cx);
        cx.notify();
    }

    fn active_editor(&self) -> Option<&Entity<Editor>> {
        self.active.and_then(|index| self.editors.get(index))
    }

    fn on_tree_event(
        &mut self,
        _: &Entity<FileTree>,
        event: &TreeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TreeEvent::Open(path) => {
                self.open_path(path, true, window, cx);
            }
            TreeEvent::Dismiss => self.focus_editor(window, cx),
            TreeEvent::Create { dir, name, is_dir } => {
                self.create_entry(dir, name, *is_dir, window, cx);
            }
            TreeEvent::Rename { from, name } => {
                self.rename_entry(from, name, cx);
            }
            TreeEvent::Trash(path) => self.trash_entry(path.clone(), window, cx),
            TreeEvent::ContextMenu {
                path,
                is_dir,
                position,
            } => {
                self.show_tree_menu(path.clone(), *is_dir, *position, window, cx);
            }
            // A refused name: the field stays open to fix it, so the hint can go by itself.
            TreeEvent::Notice(message) => {
                self.push_notice(message.clone(), Level::Info, cx);
            }
        }
    }

    fn on_editor_event(
        &mut self,
        editor: &Entity<Editor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::TitleChanged | EditorEvent::Changed => {
                self.schedule_save(cx);
                cx.notify();
            }
            EditorEvent::OpenLocation { path, start, end } => {
                if let Some(target) = self.open_path(path, true, window, cx) {
                    let (start, end) = (*start, *end);
                    target.update(cx, |target, cx| target.go_to(start, end, cx));
                }
            }
            EditorEvent::Jumped(from) => {
                if let Some(location) = location_in(editor, *from, cx) {
                    self.push_back(location, cx);
                    self.clear_forward(cx);
                }
            }
            EditorEvent::DiskCheckOwed => {
                self.request_disk_check(DiskScope::Only(vec![editor.entity_id()]), cx);
            }
            EditorEvent::ContextMenu { position } => {
                self.show_editor_menu(*position, window, cx);
            }
        }
    }

    // ── closing ───────────────────────────────────────────────────────────────────────

    /// Runs `then` once the unsaved changes in `editors` are saved or given up, as the user
    /// chooses; nothing happens if they cancel.
    fn confirm_unsaved(
        &mut self,
        editors: Vec<Entity<Editor>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.confirm_unsaved_or(editors, window, cx, then, |_, _, _| {});
    }

    /// `confirm_unsaved`, running `on_cancel` instead of `then` when the user cancels, a save
    /// fails, or another prompt is already up (this one then isn't shown). Exactly one of the
    /// two runs, unless the window goes first; a held system quit relies on that.
    fn confirm_unsaved_or(
        &mut self,
        editors: Vec<Entity<Editor>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        on_cancel: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.unsaved == Unsaved::Asking {
            on_cancel(self, window, cx);
            return;
        }
        let dirty: Vec<Entity<Editor>> = editors
            .into_iter()
            .filter(|editor| editor.read(cx).is_dirty())
            .collect();
        if dirty.is_empty() {
            then(self, window, cx);
            return;
        }
        let names: Vec<SharedString> = dirty.iter().map(|editor| editor.read(cx).title()).collect();
        let (message, detail, buttons) = if let [name] = names.as_slice() {
            (
                format!("Do you want to save the changes you made to {name}?"),
                "Your changes will be lost if you don't save them.".to_owned(),
                ["Save", "Don't Save", "Cancel"],
            )
        } else {
            (
                format!(
                    "Do you want to save the changes you made to {} files?",
                    names.len()
                ),
                format!(
                    "{}\n\nYour changes will be lost if you don't save them.",
                    names.join("\n")
                ),
                ["Save All", "Don't Save", "Cancel"],
            )
        };
        let answer = window.prompt(PromptLevel::Warning, &message, Some(&detail), &buttons, cx);
        if self.unsaved == Unsaved::Idle {
            self.unsaved = Unsaved::Asking;
        }
        cx.spawn_in(window, async move |this, cx| {
            let go_on = match answer.await {
                Ok(0) => {
                    let mut saved = true;
                    for editor in dirty {
                        if !save_editor(&this, &editor, cx).await {
                            saved = false;
                            break;
                        }
                    }
                    saved
                }
                Ok(1) => true,
                _ => false,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.unsaved == Unsaved::Asking {
                    this.unsaved = Unsaved::Idle;
                }
                if go_on {
                    then(this, window, cx);
                } else {
                    on_cancel(this, window, cx);
                }
            });
        })
        .detach();
    }

    fn close_editor_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editors.get(index).cloned() else {
            return;
        };
        let id = editor.entity_id();
        self.confirm_unsaved(vec![editor], window, cx, move |this, window, cx| {
            if let Some(index) = this
                .editors
                .iter()
                .position(|editor| editor.entity_id() == id)
            {
                this.remove_editor(index, window, cx);
            }
        });
    }

    fn remove_editor(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editors.remove(index);
        self.editor_subscriptions.remove(&editor.entity_id());
        // Its anchors go with its text: Back and Forward keep where they had got to.
        for location in self.back.iter_mut().chain(&mut self.forward) {
            if let Some((id, anchor)) = location.anchor
                && id == editor.entity_id()
            {
                location.offset = editor.read(cx).resolve(anchor).unwrap_or(location.offset);
                location.anchor = None;
            }
        }
        editor.update(cx, |editor, cx| {
            if let Some(path) = editor.path() {
                self.closed.push(path.to_owned());
            }
            editor.detach_server(cx);
        });
        if self.editors.is_empty() {
            self.active = None;
            self.tree.update(cx, |tree, cx| tree.reveal(None, cx));
            window.focus(&self.focus_handle);
        } else {
            let next = match self.active {
                Some(active) if active > index => active - 1,
                Some(active) if active == index => index.min(self.editors.len() - 1),
                Some(active) => active,
                None => 0,
            };
            self.active = None;
            self.activate(next, window, cx);
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Closes `targets` (asking about the dirty ones first), then puts `keep` back in
    /// front if it survived: `remove_editor` activates a neighbour as each tab goes.
    fn close_editors(
        &mut self,
        targets: Vec<Entity<Editor>>,
        keep: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let ids: Vec<EntityId> = targets.iter().map(Entity::entity_id).collect();
        self.confirm_unsaved(targets, window, cx, move |this, window, cx| {
            // Found again by id and taken from the back, so the indices still to go
            // don't shift as editors come out.
            let mut indices: Vec<usize> = ids
                .iter()
                .filter_map(|id| {
                    this.editors
                        .iter()
                        .position(|editor| editor.entity_id() == *id)
                })
                .collect();
            indices.sort_unstable_by(|a, b| b.cmp(a));
            indices.dedup();
            for index in indices {
                this.remove_editor(index, window, cx);
            }
            if let Some(index) = keep.and_then(|id| {
                this.editors
                    .iter()
                    .position(|editor| editor.entity_id() == id)
            }) {
                this.activate(index, window, cx);
            }
        });
    }

    fn close_other_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active_editor().cloned() else {
            return;
        };
        let targets: Vec<Entity<Editor>> = self
            .editors
            .iter()
            .filter(|editor| editor.entity_id() != active.entity_id())
            .cloned()
            .collect();
        self.close_editors(targets, Some(active.entity_id()), window, cx);
    }

    fn close_editors_to_right(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active else {
            return;
        };
        let keep = self.editors.get(active).map(Entity::entity_id);
        let targets: Vec<Entity<Editor>> = self.editors.iter().skip(active + 1).cloned().collect();
        self.close_editors(targets, keep, window, cx);
    }

    fn close_saved_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let keep = self.active_editor().map(Entity::entity_id);
        let targets: Vec<Entity<Editor>> = self
            .editors
            .iter()
            .filter(|editor| !editor.read(cx).is_dirty())
            .cloned()
            .collect();
        self.close_editors(targets, keep, window, cx);
    }

    /// Closes every editor without asking: the caller has dealt with unsaved changes.
    fn remove_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while !self.editors.is_empty() {
            self.remove_editor(self.editors.len() - 1, window, cx);
        }
    }

    fn should_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.unsaved == Unsaved::Departed {
            return true;
        }
        let editors = self.editors.clone();
        if self.unsaved == Unsaved::Idle && editors.iter().all(|editor| !editor.read(cx).is_dirty())
        {
            self.depart(cx);
            return true;
        }
        self.confirm_unsaved(editors, window, cx, |this, window, cx| {
            // Before the window goes: the session is written with its tabs, and the
            // language servers end, as when nothing was dirty.
            this.depart(cx);
            window.remove_window();
        });
        false
    }

    /// Quit (the menu, Cmd-Q, Restart to Update): quits once unsaved changes are saved or
    /// given up; with `reopen`, the new Kiled opens once this one is gone. A cancelled prompt
    /// changes nothing. While a prompt is up it does nothing: that prompt may be holding a
    /// system quit (a logout), and turning this Quit away the usual way would answer it no.
    fn quit(&mut self, reopen: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved == Unsaved::Asking {
            return;
        }
        self.quit_or(reopen, window, cx, |_, _, _| {});
    }

    /// The Quit flow: `cx.quit()` once unsaved changes are dealt with, else `on_cancel`.
    fn quit_or(
        &mut self,
        reopen: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_cancel: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let editors = self.editors.clone();
        self.confirm_unsaved_or(
            editors,
            window,
            cx,
            move |this, _, cx| {
                this.depart(cx);
                if reopen {
                    update::reopen_on_quit(cx);
                }
                cx.quit();
            },
            on_cancel,
        );
    }

    /// The system asks to quit (Dock, logout, `osascript`): yes at once when nothing is
    /// unsaved; otherwise the Quit flow runs, and its answer (`cx.quit()` or
    /// `cx.cancel_quit()`) ends the held quit. With another prompt up, the answer is no at
    /// once (`cx.cancel_quit()`), not a second prompt.
    fn should_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.unsaved == Unsaved::Departed {
            return true;
        }
        if self.unsaved == Unsaved::Idle
            && self
                .editors
                .iter()
                .all(|editor| !editor.read(cx).is_dirty())
        {
            self.depart(cx);
            return true;
        }
        // Quit from the Dock leaves Kiled in the background, where the prompt can't be seen.
        cx.activate(true);
        window.activate_window();
        self.quit_or(false, window, cx, |_, _, cx| cx.cancel_quit());
        false
    }

    /// Saves what the next launch reopens and ends the language servers.
    fn depart(&mut self, cx: &mut Context<Self>) {
        self.unsaved = Unsaved::Departed;
        self.save_now(cx);
        self.lsp.read(cx).terminate_all();
    }

    // ── saving ────────────────────────────────────────────────────────────────────────

    fn save_active(&mut self, as_new: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        if as_new {
            let target = editor.downgrade();
            let directory = editor
                .read(cx)
                .path()
                .and_then(Path::parent)
                .map(Path::to_owned)
                .or_else(|| self.folder.clone())
                .unwrap_or_else(home);
            let name = save_as_name(editor.read(cx));
            let chosen = cx.prompt_for_new_path(&directory, Some(&name));
            cx.spawn_in(window, async move |this, cx| {
                let Ok(Ok(Some(path))) = chosen.await else {
                    return;
                };
                let Some(target) = target.upgrade() else {
                    return;
                };
                let saved = save_as(&this, &target, path, cx).await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(Err(err)) = saved {
                        this.push_notice(err, Level::Error, cx);
                    }
                    this.tree.update(cx, FileTree::refresh);
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            save_editor(&this, &editor, cx).await;
        })
        .detach();
    }

    fn save_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dirty: Vec<Entity<Editor>> = self
            .editors
            .iter()
            .filter(|editor| editor.read(cx).is_dirty())
            .cloned()
            .collect();
        cx.spawn_in(window, async move |this, cx| {
            for editor in dirty {
                if !save_editor(&this, &editor, cx).await {
                    return;
                }
            }
        })
        .detach();
    }

    fn reveal_in_finder(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self
            .active_editor()
            .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
        else {
            return;
        };
        self.reveal_in_finder_of(&path, cx);
    }

    fn reveal_in_finder_of(&mut self, path: &Path, cx: &mut Context<Self>) {
        let name = files::display_name(path);
        // Finder has nothing to select for a file deleted meanwhile, and `open -R` would
        // fail where no one sees it.
        if std::fs::symlink_metadata(path).is_err() {
            self.push_notice(
                format!("Can't reveal {name} in Finder: it no longer exists."),
                Level::Error,
                cx,
            );
            return;
        }
        // `open -R` selects the file in a Finder window; it is fire-and-forget.
        if let Err(err) = std::process::Command::new("/usr/bin/open")
            .arg("-R")
            .arg(path)
            .spawn()
        {
            log::error!("revealing {} in Finder: {err}", path.display());
            self.push_notice(
                format!("Can't reveal {name} in Finder: {err}."),
                Level::Error,
                cx,
            );
        }
    }

    fn copy_path(&mut self, relative: bool, cx: &mut Context<Self>) {
        let Some(path) = self
            .active_editor()
            .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
        else {
            return;
        };
        self.copy_path_of(&path, relative, cx);
    }

    fn copy_path_of(&mut self, path: &Path, relative: bool, cx: &mut Context<Self>) {
        let text = match (&self.folder, relative) {
            (Some(folder), true) => path.strip_prefix(folder).map_or_else(
                |_| path.display().to_string(),
                |rest| rest.display().to_string(),
            ),
            _ => path.display().to_string(),
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    // ── context menu ────────────────────────────────────────────────────────────────

    /// Opens the right-click menu at `position`, taking focus so Escape closes it.
    fn show_context_menu(
        &mut self,
        position: Point<Pixels>,
        items: Vec<MenuItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu_prev_focus = window.focused(cx);
        self.context_menu = Some(ContextMenu {
            position,
            items,
            highlighted: None,
        });
        window.focus(&self.context_menu_focus);
        cx.notify();
    }

    /// ↑/↓ in the open menu: the highlight moves to the previous or next enabled row.
    fn step_context_menu(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.context_menu {
            menu.highlighted = menu.step(forward);
            cx.notify();
        }
    }

    /// The pointer over a row highlights it, so the keys go on from where it is.
    fn highlight_context_menu(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.context_menu
            && menu.highlighted != Some(index)
        {
            menu.highlighted = Some(index);
            cx.notify();
        }
    }

    fn unhighlight_context_menu(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.context_menu
            && menu.highlighted.take().is_some()
        {
            cx.notify();
        }
    }

    /// Enter in the open menu: runs the highlighted row, as a click on it would.
    fn confirm_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let action = self.context_menu.as_ref().and_then(|menu| {
            match menu.items.get(menu.highlighted?)? {
                MenuItem::Action {
                    enabled: true,
                    action,
                    ..
                } => Some(action.clone()),
                _ => None,
            }
        });
        let Some(action) = action else {
            return;
        };
        self.hide_context_menu(window, cx);
        self.run_menu_action(action, window, cx);
    }

    /// Closes the menu and gives the focus back to whatever had it before.
    fn hide_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some()
            && let Some(prev) = self.context_menu_prev_focus.take()
        {
            window.focus(&prev);
        }
        cx.notify();
    }

    /// The tab menu: close (others, to the right, saved, all), then the file's path.
    fn show_tab_menu(
        &mut self,
        index: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editors.get(index) else {
            return;
        };
        let path = editor.read(cx).path().map(Path::to_owned);
        let id = editor.entity_id();
        let count = self.editors.len();
        let in_folder = path.as_ref().is_some_and(|path| {
            self.folder
                .as_ref()
                .is_some_and(|folder| path.starts_with(folder))
        });
        let item = |label, enabled, action| MenuItem::Action {
            label,
            enabled,
            action,
        };
        let items = vec![
            item("Close", true, MenuAction::CloseTab(id)),
            item("Close Others", count > 1, MenuAction::CloseOtherTabs(id)),
            item(
                "Close to the Right",
                index + 1 < count,
                MenuAction::CloseTabsToRight(id),
            ),
            item(
                "Close Saved",
                self.editors
                    .iter()
                    .any(|editor| !editor.read(cx).is_dirty()),
                MenuAction::CloseSavedTabs(id),
            ),
            item(
                "Close All",
                !self.editors.is_empty(),
                MenuAction::CloseAllTabs,
            ),
            MenuItem::Separator,
            item(
                "Copy Path",
                path.is_some(),
                MenuAction::CopyPath(path.clone().unwrap_or_default()),
            ),
            item(
                "Copy Relative Path",
                in_folder,
                MenuAction::CopyRelativePath(path.clone().unwrap_or_default()),
            ),
            item(
                "Reveal in Finder",
                path.is_some(),
                MenuAction::RevealInFinder(path.unwrap_or_default()),
            ),
        ];
        self.show_context_menu(position, items, window, cx);
    }

    /// The explorer menu: files open and reveal; folders create inside and expand.
    fn show_tree_menu(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let in_folder = self
            .folder
            .as_ref()
            .is_some_and(|folder| path.starts_with(folder));
        let item = |label, enabled, action| MenuItem::Action {
            label,
            enabled,
            action,
        };
        let mut items: Vec<MenuItem> = Vec::new();
        if is_dir {
            items.extend([
                item("New File…", true, MenuAction::NewFileIn(path.clone())),
                item("New Folder…", true, MenuAction::NewFolderIn(path.clone())),
                MenuItem::Separator,
            ]);
            let expanded = self.tree.read(cx).is_expanded(&path);
            items.push(item(
                if expanded { "Collapse" } else { "Expand" },
                true,
                MenuAction::ToggleFolder(path.clone()),
            ));
            items.push(MenuItem::Separator);
        } else {
            items.push(item("Open", true, MenuAction::OpenFile(path.clone())));
            items.push(MenuItem::Separator);
        }
        items.extend([
            item("Copy Path", true, MenuAction::CopyPath(path.clone())),
            item(
                "Copy Relative Path",
                in_folder,
                MenuAction::CopyRelativePath(path.clone()),
            ),
            item(
                "Reveal in Finder",
                true,
                MenuAction::RevealInFinder(path.clone()),
            ),
            MenuItem::Separator,
            item("Rename", true, MenuAction::Rename(path.clone())),
            item("Move to Trash", true, MenuAction::Trash(path)),
        ]);
        self.show_context_menu(position, items, window, cx);
    }

    /// The editor menu: the clipboard actions, run on the focused editor.
    fn show_editor_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let item = |label, enabled, action| MenuItem::Action {
            label,
            enabled,
            action,
        };
        let items = vec![
            item("Cut", true, MenuAction::Cut),
            item("Copy", true, MenuAction::Copy),
            item("Paste", true, MenuAction::Paste),
            MenuItem::Separator,
            item("Select All", true, MenuAction::SelectAll),
        ];
        self.show_context_menu(position, items, window, cx);
    }

    fn run_menu_action(&mut self, action: MenuAction, window: &mut Window, cx: &mut Context<Self>) {
        // The tab the menu was opened on, where it is now; gone, its actions do nothing.
        let tab = |this: &Self, id: EntityId| {
            this.editors
                .iter()
                .position(|editor| editor.entity_id() == id)
        };
        match action {
            MenuAction::CloseTab(id) => {
                if let Some(index) = tab(self, id) {
                    self.close_editor_at(index, window, cx);
                }
            }
            MenuAction::CloseOtherTabs(id) => {
                if let Some(index) = tab(self, id) {
                    self.close_other_editors_from(index, window, cx);
                }
            }
            MenuAction::CloseTabsToRight(id) => {
                if let Some(index) = tab(self, id) {
                    self.close_editors_to_right_from(index, window, cx);
                }
            }
            MenuAction::CloseSavedTabs(id) => {
                if let Some(index) = tab(self, id) {
                    self.close_saved_editors_keeping(index, window, cx);
                }
            }
            MenuAction::CloseAllTabs => {
                let editors = self.editors.clone();
                self.confirm_unsaved(editors, window, cx, Workspace::remove_all);
            }
            MenuAction::CopyPath(path) => self.copy_path_of(&path, false, cx),
            MenuAction::CopyRelativePath(path) => self.copy_path_of(&path, true, cx),
            MenuAction::RevealInFinder(path) => self.reveal_in_finder_of(&path, cx),
            MenuAction::OpenFile(path) => {
                self.open_path(&path, true, window, cx);
            }
            MenuAction::NewFileIn(dir) => self.tree.update(cx, |tree, cx| {
                tree.begin_create_in(&dir, false, window, cx);
            }),
            MenuAction::NewFolderIn(dir) => self.tree.update(cx, |tree, cx| {
                tree.begin_create_in(&dir, true, window, cx);
            }),
            MenuAction::ToggleFolder(path) => self.tree.update(cx, |tree, cx| {
                tree.toggle_expanded(&path, cx);
            }),
            MenuAction::Rename(path) => self.tree.update(cx, |tree, cx| {
                tree.begin_rename_at(&path, window, cx);
            }),
            MenuAction::Trash(path) => self.trash_entry(path, window, cx),
            MenuAction::Cut => window.dispatch_action(Box::new(crate::editor::Cut), cx),
            MenuAction::Copy => window.dispatch_action(Box::new(crate::editor::Copy), cx),
            MenuAction::Paste => window.dispatch_action(Box::new(crate::editor::Paste), cx),
            MenuAction::SelectAll => {
                window.dispatch_action(Box::new(crate::editor::SelectAll), cx);
            }
        }
    }

    /// Closes every editor but `index` (the tab the menu was opened on), asking first.
    fn close_other_editors_from(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(keep) = self.editors.get(index).map(Entity::entity_id) else {
            return;
        };
        let targets: Vec<Entity<Editor>> = self
            .editors
            .iter()
            .filter(|editor| editor.entity_id() != keep)
            .cloned()
            .collect();
        self.close_editors(targets, Some(keep), window, cx);
    }

    /// Closes the editors to `index`'s right, keeping the clicked tab in front.
    fn close_editors_to_right_from(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keep = self.editors.get(index).map(Entity::entity_id);
        let targets: Vec<Entity<Editor>> = self.editors.iter().skip(index + 1).cloned().collect();
        self.close_editors(targets, keep, window, cx);
    }

    /// Closes every saved editor; the clicked tab stays in front if it survives it.
    fn close_saved_editors_keeping(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keep = self.editors.get(index).map(Entity::entity_id);
        let targets: Vec<Entity<Editor>> = self
            .editors
            .iter()
            .filter(|editor| !editor.read(cx).is_dirty())
            .cloned()
            .collect();
        self.close_editors(targets, keep, window, cx);
    }

    /// Puts the file in front back as it is on disk, as one undoable step.
    fn revert_active(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        if editor.read(cx).path().is_none() {
            return;
        }
        if let Err(err) = editor.update(cx, Editor::reload) {
            self.push_notice(err, Level::Error, cx);
        }
    }

    /// Restart Language Server: the one serving the file in front (for one that is stuck),
    /// or, with no file open, every server, there being no other way to reach them.
    fn restart_language_server(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor() else {
            self.lsp.update(cx, |lsp, cx| lsp.restart(None, cx));
            return;
        };
        let editor = editor.read(cx);
        if let Some(id) = editor.server {
            self.lsp.update(cx, |lsp, cx| lsp.restart_id(id, cx));
        } else {
            let name = file_name_of(editor);
            self.push_notice(
                format!("No language server is running for {name}."),
                Level::Info,
                cx,
            );
        }
    }

    // ── session ───────────────────────────────────────────────────────────────────────

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        if self.store.is_none() || self.save_task.is_some() {
            return;
        }
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_INTERVAL).await;
            let _ = this.update(cx, |this, cx| {
                this.save_task = None;
                this.save_now(cx);
            });
        }));
    }

    fn snapshot(&self, cx: &App) -> Session {
        let mut active = 0;
        let mut active_path = None;
        // How far the file kept as active is from the active tab: an untitled tab isn't
        // saved, so the nearest file stands in for it (the left one on a tie).
        let mut nearest = usize::MAX;
        let mut files = Vec::new();
        for (index, editor) in self.editors.iter().enumerate() {
            let editor = editor.read(cx);
            let Some(path) = editor.path() else {
                continue;
            };
            let distance = self
                .active
                .map_or(usize::MAX, |active| active.abs_diff(index));
            if distance < nearest {
                nearest = distance;
                active = files.len();
                active_path = Some(path.to_owned());
            }
            let (line, column) = editor.cursor_position();
            files.push(SavedFile {
                path: path.to_owned(),
                line,
                column,
            });
        }
        Session {
            folder: self.folder.clone(),
            files,
            active,
            active_path,
            sidebar: self.sidebar,
            window: self.frame,
        }
    }

    fn save_now(&mut self, cx: &mut Context<Self>) {
        self.save_task = None;
        if let Some(store) = &self.store
            && let Err(err) = store.save(&self.snapshot(cx))
        {
            log::error!("saving the session: {err}");
        }
    }

    // ── window activation ─────────────────────────────────────────────────────────────

    fn on_activated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_config_if_changed(window, cx);
        self.tree.update(cx, FileTree::refresh_in_background);
        self.scan_project(cx);
        // A server that crashed or wasn't found gets another try: the user may have
        // installed or fixed it meanwhile.
        self.lsp.update(cx, Lsp::retry_dead);
        self.check_disk(cx);
    }

    /// Looks at every open file on disk, off the main thread (a stat each, and a read of
    /// each changed clean file, on a slow or network disk add up), then reloads, marks
    /// deleted or marks in conflict on the main thread. An editor edited, saved or
    /// reloaded while its check ran keeps what it has: [`Editor::apply_disk_check`]
    /// refuses a check its editor has moved past.
    fn check_disk(&mut self, cx: &mut Context<Self>) {
        self.request_disk_check(DiskScope::All, cx);
    }

    /// One check runs at a time: one asked for meanwhile (the app switched to and away
    /// again on a slow disk) waits for it rather than cancelling it, so each ends and is
    /// applied; checks asked for while one runs make one more, covering them all.
    fn request_disk_check(&mut self, scope: DiskScope, cx: &mut Context<Self>) {
        if self.disk_running {
            self.disk_again = Some(match self.disk_again.take() {
                Some(queued) => queued.merge(scope),
                None => scope,
            });
            return;
        }
        let checks: Vec<(WeakEntity<Editor>, DiskCheck)> = self
            .editors
            .iter()
            .filter(|editor| scope.covers(editor.entity_id()))
            .filter_map(|editor| Some((editor.downgrade(), editor.read(cx).disk_check()?)))
            .collect();
        if checks.is_empty() {
            return;
        }
        self.disk_running = true;
        let run = cx.background_spawn(async move {
            checks
                .into_iter()
                .map(|(editor, check)| (editor, check.run()))
                .collect::<Vec<_>>()
        });
        self.disk_task = Some(cx.spawn(async move |this, cx| {
            let reports = run.await;
            let _ = this.update(cx, |this, cx| {
                this.disk_running = false;
                #[cfg(test)]
                {
                    this.disk_checks += 1;
                }
                for (editor, report) in reports {
                    // A tab closed meanwhile is gone from the window, though something
                    // may still hold its editor: nothing to reload or tell.
                    if let Some(editor) = editor.upgrade()
                        && this.editors.contains(&editor)
                    {
                        this.apply_disk_report(&editor, report, cx);
                    }
                }
                if let Some(scope) = this.disk_again.take() {
                    this.request_disk_check(scope, cx);
                }
                cx.notify();
            });
        }));
    }

    fn apply_disk_report(
        &mut self,
        editor: &Entity<Editor>,
        report: DiskReport,
        cx: &mut Context<Self>,
    ) {
        let outcome = editor.update(cx, |editor, cx| editor.apply_disk_check(report, cx));
        let (title, name) = {
            let editor = editor.read(cx);
            (editor.title(), file_name_of(editor))
        };
        match outcome {
            DiskOutcome::Unchanged
            | DiskOutcome::Stale
            | DiskOutcome::Reloaded
            | DiskOutcome::Deleted { newly: false }
            | DiskOutcome::Conflict { newly: false } => {}
            // Told once, when the title turns to "(deleted)"; the tab stays unsaved until
            // it is saved (which writes the file again) or closed (which asks).
            DiskOutcome::Deleted { newly: true } => self.push_notice(
                format!(
                    "{name} was deleted on disk. Its contents are still here; save to write it again."
                ),
                Level::Warning,
                cx,
            ),
            DiskOutcome::Conflict { newly: true } => self.push_notice(
                format!(
                    "{title} changed on disk. Your unsaved edits are kept; saving asks before replacing the file."
                ),
                Level::Warning,
                cx,
            ),
            DiskOutcome::Failed(err) => self.push_notice(err, Level::Error, cx),
        }
    }

    /// Also called by the Settings window right after it writes a file.
    pub fn reload_config_if_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stamp = config::stamp();
        if stamp != self.config {
            self.config = stamp;
            let notices = config::apply(cx);
            self.replace_config_notices(notices, cx);
            self.base_font_size = f32::from(cx.global::<Settings>().font_size);
            self.sync_blink(window, cx);
            for editor in &self.editors {
                editor.update(cx, |_, cx| cx.notify());
            }
            // The explorer is a cached view: without this it keeps the old theme.
            self.tree.update(cx, |_, cx| cx.notify());
            window.refresh();
            cx.notify();
        }
    }

    // ── notices ───────────────────────────────────────────────────────────────────────

    /// Shows `text`; the same text already showing moves to the end instead of stacking.
    fn push_notice(&mut self, text: impl Into<SharedString>, level: Level, cx: &mut Context<Self>) {
        self.add_notice(text.into(), level, false, cx);
    }

    /// What came up before the window opened: the config files' problems (told apart, so
    /// a reload replaces them), then the session's.
    fn show_launch_notices(&mut self, notices: Vec<SharedString>, cx: &mut Context<Self>) {
        for text in notices {
            if config::is_config_notice(&text, cx) {
                self.push_config_notice(text, cx);
            } else {
                self.push_notice(text, Level::Warning, cx);
            }
        }
    }

    fn push_config_notice(&mut self, text: SharedString, cx: &mut Context<Self>) {
        self.add_notice(text, Level::Warning, true, cx);
    }

    fn add_notice(
        &mut self,
        text: SharedString,
        level: Level,
        config: bool,
        cx: &mut Context<Self>,
    ) {
        self.notices.retain(|notice| notice.text != text);
        let id = self.next_notice;
        self.next_notice += 1;
        self.notices.push(Notice {
            id,
            text,
            level,
            config,
        });
        // Over the cap, an older notice gives way: an info one first, then a warning, an
        // error last, so a routine message never pushes out a failure. The new one stays.
        while self.notices.len() > MAX_NOTICES {
            let older = &self.notices[..self.notices.len() - 1];
            let Some(at) = [Level::Info, Level::Warning, Level::Error]
                .into_iter()
                .find_map(|level| older.iter().position(|notice| notice.level == level))
            else {
                break;
            };
            self.notices.remove(at);
        }
        if level == Level::Info {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(INFO_NOTICE_LIFETIME).await;
                let _ = this.update(cx, |this, cx| this.dismiss_notice(id, cx));
            })
            .detach();
        }
        cx.notify();
    }

    /// The config files' problems as of now: those of the last reload go, any other
    /// notice (a failed save, a file changed on disk) stays.
    fn replace_config_notices(&mut self, notices: Vec<SharedString>, cx: &mut Context<Self>) {
        self.notices.retain(|notice| !notice.config);
        for text in notices {
            self.push_config_notice(text, cx);
        }
        cx.notify();
    }

    fn dismiss_notice(&mut self, id: u64, cx: &mut Context<Self>) {
        self.notices.retain(|notice| notice.id != id);
        cx.notify();
    }

    /// Runs one cursor timer, only while blinking is on and the window is active, for the
    /// active editor only.
    fn sync_blink(&mut self, window: &Window, cx: &mut Context<Self>) {
        let wanted = cx.global::<Settings>().cursor_blink && window.is_window_active();
        if wanted == self.blink.is_some() {
            return;
        }
        if wanted {
            self.blink = Some(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(BLINK_INTERVAL).await;
                    let blinked = this.update(cx, |this, cx| {
                        if let Some(editor) = this.active_editor() {
                            editor.update(cx, Editor::blink);
                        }
                    });
                    if blinked.is_err() {
                        return;
                    }
                }
            }));
        } else {
            self.blink = None;
            for editor in &self.editors {
                editor.update(cx, Editor::show_cursor);
            }
        }
    }

    fn set_font_size(&mut self, change: impl FnOnce(f32) -> f32, cx: &mut Context<Self>) {
        let settings = cx.global::<Settings>();
        let size = change(f32::from(settings.font_size)).clamp(6., 72.);
        let updated = Settings {
            font_size: px(size),
            ..settings.clone()
        };
        cx.set_global(updated);
        for editor in &self.editors {
            editor.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    // ── actions ───────────────────────────────────────────────────────────────────────

    fn new_file(&mut self, _: &NewFile, window: &mut Window, cx: &mut Context<Self>) {
        let number = self.next_untitled;
        self.next_untitled += 1;
        let lsp = self.lsp.clone();
        let editor = cx.new(|cx| Editor::new(None, "", None, number, lsp, window, cx));
        let index = self.insert_editor(editor, window, cx);
        self.activate(index, window, cx);
    }

    #[expect(clippy::unused_self, reason = "an action handler")]
    fn open(&mut self, _: &Open, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("Open".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| this.open_paths(paths, window, cx));
        })
        .detach();
    }

    /// Opens files in editors and a folder as the workspace's folder (asking about unsaved
    /// changes first, since its editors close).
    pub fn open_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let (folders, files): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.into_iter().partition(|path| path.is_dir());
        let open_files = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            for file in &files {
                this.open_path(file, true, window, cx);
            }
        };
        let Some(folder) = folders
            .into_iter()
            .next()
            .filter(|folder| Some(folder) != self.folder.as_ref())
        else {
            open_files(self, window, cx);
            return;
        };
        // The files come after the switch: switching closes the editors that are open.
        let editors = self.editors.clone();
        self.confirm_unsaved(editors, window, cx, move |this, window, cx| {
            this.remove_all(window, cx);
            this.lsp.update(cx, Lsp::stop_all);
            // The editors are gone, and their anchors with them.
            this.back.clear();
            this.forward.clear();
            this.recent.clear();
            this.set_folder(Some(folder), cx);
            this.sidebar = true;
            open_files(this, window, cx);
        });
    }

    fn reopen_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(path) = self.closed.pop() {
            if self.editor_for(&path, cx).is_none() && path.exists() {
                self.open_path(&path, true, window, cx);
                return;
            }
        }
    }

    fn cycle(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.editors.len();
        if count < 2 {
            return;
        }
        let active = self.active.unwrap_or(0);
        let next = if forward {
            (active + 1) % count
        } else {
            (active + count - 1) % count
        };
        self.activate(next, window, cx);
    }

    fn open_picker(&mut self, prefix: &str, window: &mut Window, cx: &mut Context<Self>) {
        // With no file open there is no line to go to: say so rather than open a box that
        // can't do anything.
        if prefix == ":" && self.active_editor().is_none() {
            self.push_notice("Open a file to go to a line.", Level::Info, cx);
            return;
        }
        if let Some(picker) = self.picker.clone() {
            // Pressed again, the box steps down its list, as VS Code's does; another
            // box's key turns it into that box.
            picker.update(cx, |picker, cx| {
                if picker.is_mode_of(prefix, cx) {
                    picker.select_next(cx);
                } else {
                    picker.reset(prefix, cx);
                }
            });
            return;
        }
        let files = self.quick_open_files(cx);
        let table = config::keymap_table(cx).to_vec();
        let lines = self
            .active_editor()
            .map_or(0, |editor| editor.read(cx).document().rope().len_lines());
        self.picker_prev_focus = window.focused(cx);
        let picker = cx.new(|cx| Picker::new(prefix, files, &table, lines, window, cx));
        let subscription = cx.subscribe_in(&picker, window, Self::on_picker_event);
        self.editor_subscriptions
            .insert(picker.entity_id(), subscription);
        window.focus(&picker.focus_handle(cx));
        self.picker = Some(picker);
        cx.notify();
    }

    /// Closes the picker. Focus moves only if the picker still had it: when it closed
    /// because the focus went elsewhere (the explorer, a context menu), it stays there.
    /// `to_editor` sends it to the editor (a file or line was picked) rather than back to
    /// where it was before the picker opened.
    fn close_picker(&mut self, to_editor: bool, window: &mut Window, cx: &mut Context<Self>) {
        let prev = self.picker_prev_focus.take();
        let Some(picker) = self.picker.take() else {
            return;
        };
        self.editor_subscriptions.remove(&picker.entity_id());
        let own = picker.focus_handle(cx);
        // A menu opened over the picker gives focus back to the editor, not to the field
        // that is now gone.
        if self.context_menu_prev_focus.as_ref() == Some(&own) {
            self.context_menu_prev_focus = None;
            if let Some(editor) = self.active_editor() {
                self.context_menu_prev_focus = Some(editor.focus_handle(cx));
            }
        }
        // What had focus may be gone meanwhile: the explorer hidden (Cmd-B), the editor
        // closed. Then the keys go to the editor in front instead.
        let prev = prev.filter(|prev| {
            (self.sidebar && *prev == self.tree.focus_handle(cx))
                || self
                    .editors
                    .iter()
                    .any(|editor| editor.focus_handle(cx) == *prev)
        });
        if own.contains_focused(window, cx) || window.focused(cx).is_none() {
            match prev.filter(|_| !to_editor) {
                Some(prev) => window.focus(&prev),
                None => self.focus_editor(window, cx),
            }
        }
        cx.notify();
    }

    /// The keys go to the editor in front, or to the window when no file is open.
    fn focus_editor(&self, window: &mut Window, cx: &App) {
        match self.active_editor() {
            Some(editor) => window.focus(&editor.focus_handle(cx)),
            None => window.focus(&self.focus_handle),
        }
    }

    /// What Quick Open searches: the folder's files, and the files opened lately, the one
    /// in front left out (Enter on it would do nothing).
    fn quick_open_files(&self, cx: &App) -> Files {
        let front = self
            .active_editor()
            .and_then(|editor| editor.read(cx).path().map(Path::to_owned));
        let recent = self
            .recent
            .iter()
            .filter(|path| Some(*path) != front.as_ref() && path.is_file())
            .map(|path| match &self.folder {
                Some(folder) => path
                    .strip_prefix(folder)
                    .map_or_else(|_| path.clone(), Path::to_owned),
                None => path.clone(),
            })
            .collect();
        Files {
            project: Arc::clone(&self.project_files),
            recent,
            listing: matches!(self.listing, Listing::Running { .. }),
            folder: self.folder.is_some(),
        }
    }

    /// Gives an open Quick Open box the files as they are now.
    fn feed_picker(&mut self, cx: &mut Context<Self>) {
        if let Some(picker) = self.picker.clone() {
            let files = self.quick_open_files(cx);
            picker.update(cx, |picker, cx| picker.set_files(files, cx));
        }
    }

    fn on_picker_event(
        &mut self,
        _: &Entity<Picker>,
        event: &PickerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let event = event.clone();
        // Escape gives the focus back to where it was (the explorer, say); what was picked
        // happens in the editor.
        let to_editor = !matches!(event, PickerEvent::Dismissed);
        self.close_picker(to_editor, window, cx);
        match event {
            PickerEvent::Open(path) => {
                // A typed path is absolute, and `join` keeps it as it is.
                let path = match &self.folder {
                    Some(folder) => folder.join(path),
                    None => path,
                };
                let here = self.location(cx);
                if self.open_path(&path, true, window, cx).is_some() {
                    if let Some(here) = here {
                        self.push_back(here, cx);
                        self.clear_forward(cx);
                    }
                } else if let Some(here) = here {
                    self.release_location(&here, cx);
                }
            }
            PickerEvent::Run(command) => {
                if let Some(action) = command.action() {
                    cx.defer_in(window, move |_, window, cx| {
                        window.dispatch_action(action, cx);
                    });
                }
            }
            PickerEvent::GoToLine(line, column) => {
                if let Some(editor) = self.active_editor() {
                    editor.update(cx, |editor, cx| editor.go_to_line(line, column, cx));
                }
            }
            PickerEvent::Dismissed => {}
        }
    }

    /// Where the active editor's cursor is, for Back.
    fn location(&self, cx: &mut App) -> Option<Location> {
        let editor = self.active_editor()?;
        let offset = editor.read(cx).document().selections().primary().head;
        location_in(editor, offset, cx)
    }

    /// Where `location` is now: its anchor, while its tab is open and the anchor held; else
    /// where it was filed (clamped when it is reached).
    fn location_offset(&self, location: &Location, cx: &App) -> usize {
        location
            .anchor
            .and_then(|(id, anchor)| {
                self.editors
                    .iter()
                    .find(|editor| editor.entity_id() == id)
                    .and_then(|editor| editor.read(cx).resolve(anchor))
            })
            .unwrap_or(location.offset)
    }

    /// `location` is no longer kept: its anchor goes, so it isn't carried through edits.
    fn release_location(&self, location: &Location, cx: &mut App) {
        if let Some((id, anchor)) = location.anchor
            && let Some(editor) = self.editors.iter().find(|editor| editor.entity_id() == id)
        {
            editor.update(cx, |editor, _| editor.release(anchor));
        }
    }

    /// Files `location` for Back, letting the oldest go past [`BACK_LIMIT`].
    fn push_back(&mut self, location: Location, cx: &mut App) {
        self.back.push(location);
        let over = self.back.len().saturating_sub(BACK_LIMIT);
        let kept = self.back.split_off(over);
        for location in std::mem::replace(&mut self.back, kept) {
            self.release_location(&location, cx);
        }
    }

    /// Back and Forward places in `editor` follow it to `path`, where Save As put it:
    /// once its tab closes, they are reached by path.
    fn follow_save_as(&mut self, editor: EntityId, path: &Path) {
        for location in self.back.iter_mut().chain(&mut self.forward) {
            if location.anchor.is_some_and(|(id, _)| id == editor) {
                path.clone_into(&mut location.path);
            }
        }
    }

    /// A new jump drops what Forward had.
    fn clear_forward(&mut self, cx: &mut App) {
        for location in std::mem::take(&mut self.forward) {
            self.release_location(&location, cx);
        }
    }

    fn navigate(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let target = if back {
            self.back.pop()
        } else {
            self.forward.pop()
        };
        let Some(target) = target else {
            return;
        };
        let offset = self.location_offset(&target, cx);
        self.release_location(&target, cx);
        if let Some(here) = self.location(cx) {
            if back {
                self.forward.push(here);
            } else {
                self.push_back(here, cx);
            }
        }
        // Its editor, while open: the place is in its text, wherever Save As has put
        // the file since.
        let open = target.anchor.and_then(|(id, _)| {
            self.editors
                .iter()
                .position(|editor| editor.entity_id() == id)
        });
        let editor = match open {
            Some(index) => {
                self.activate(index, window, cx);
                self.editors.get(index).cloned()
            }
            None => self.open_path(&target.path, true, window, cx),
        };
        if let Some(editor) = editor {
            editor.update(cx, |editor, cx| {
                editor.select_and_center(offset..offset, cx);
            });
        }
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar = !self.sidebar;
        if !self.sidebar
            && self.tree.focus_handle(cx).is_focused(window)
            && let Some(editor) = self.active_editor()
        {
            window.focus(&editor.focus_handle(cx));
        }
        self.schedule_save(cx);
        cx.notify();
    }

    fn focus_explorer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar = true;
        window.focus(&self.tree.focus_handle(cx));
        cx.notify();
    }
}

/// Saves one editor: a file changed on disk is only replaced if the user says so (they may
/// have it reloaded instead), and an untitled one asks for a name. Returns whether the
/// editor is clean afterwards.
async fn save_editor(
    this: &WeakEntity<Workspace>,
    editor: &Entity<Editor>,
    cx: &mut AsyncWindowContext,
) -> bool {
    let Ok(Some(folder)) = this.read_with(cx, |this, _| Some(this.folder.clone())) else {
        return false;
    };
    let Ok((has_path, changed, title)) = editor.read_with(cx, |editor, _| {
        (
            editor.path().is_some(),
            editor.changed_on_disk(),
            editor.title(),
        )
    }) else {
        return false;
    };
    if !has_path {
        let directory = folder.clone().unwrap_or_else(home);
        let Ok(chosen) = cx.update(|_, cx| cx.prompt_for_new_path(&directory, Some(&title))) else {
            return false;
        };
        let Ok(Ok(Some(path))) = chosen.await else {
            return false;
        };
        let Some(saved) = save_as(this, editor, path, cx).await else {
            return false;
        };
        // A new file: the explorer lists it.
        let _ = this.update(cx, |this, cx| this.tree.update(cx, FileTree::refresh));
        return report(this, Ok(saved), cx);
    }
    if changed {
        let detail = format!(
            "{title} was changed on disk after it was opened. Overwrite replaces those changes with yours. Reload takes theirs; Undo brings yours back."
        );
        let Ok(answer) = cx.update(|window, cx| {
            window.prompt(
                PromptLevel::Warning,
                "The file has been changed on disk.",
                Some(&detail),
                &["Overwrite", "Reload from Disk", "Cancel"],
                cx,
            )
        }) else {
            return false;
        };
        match answer.await {
            Ok(0) => {}
            Ok(1) => {
                let reloaded = editor.update(cx, Editor::reload);
                return report(this, reloaded, cx);
            }
            _ => return false,
        }
    }
    let saved = editor.update(cx, Editor::save);
    report(this, saved, cx)
}

/// Save As of `editor` to `path`. `None`: the user cancelled, or the window is gone.
///
/// A file open in another tab there gives way: two editors on one file would overwrite each
/// other's saves, and open one document twice in its language server. A clean tab just
/// closes; one with unsaved changes asks first. That tab goes only once the save is done:
/// if writing fails, it stays, changes and all.
async fn save_as(
    this: &WeakEntity<Workspace>,
    editor: &Entity<Editor>,
    path: PathBuf,
    cx: &mut AsyncWindowContext,
) -> Option<Result<(), String>> {
    let saving = editor.entity_id();
    let (other, folder) = this
        .read_with(cx, |this, cx| {
            let other = this
                .editor_for_except(&path, Some(saving), cx)
                .map(|index| this.editors[index].clone());
            (other, this.folder.clone())
        })
        .ok()?;
    if let Some(other) = &other {
        let (dirty, name) = other
            .read_with(cx, |other, _| (other.is_dirty(), other.title()))
            .ok()?;
        if dirty {
            let answer = cx
                .update(|window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        &format!("{name} is open in another tab with unsaved changes."),
                        Some("Replacing it closes that tab, and its changes are lost."),
                        &["Replace", "Cancel"],
                        cx,
                    )
                })
                .ok()?;
            if !matches!(answer.await, Ok(0)) {
                return None;
            }
        }
        // Its server hears the file close before the saved editor opens it there.
        other.update(cx, Editor::detach_server).ok()?;
    }
    let saved = editor
        .update(cx, |editor, cx| {
            editor.save_as(path.clone(), folder.as_deref(), cx)
        })
        .ok();
    if matches!(saved, Some(Ok(()))) {
        let _ = this.update(cx, |this, _| this.follow_save_as(saving, &path));
    }
    if let Some(other) = other {
        let _ = this.update_in(cx, |this, window, cx| {
            if matches!(saved, Some(Ok(()))) {
                if let Some(index) = this.editors.iter().position(|open| *open == other) {
                    this.remove_editor(index, window, cx);
                }
            } else {
                other.update(cx, |other, cx| other.attach_server(folder.as_deref(), cx));
            }
        });
    }
    saved
}

fn report(
    this: &WeakEntity<Workspace>,
    saved: Result<Result<(), String>, anyhow::Error>,
    cx: &mut AsyncWindowContext,
) -> bool {
    match saved {
        // A save rewrites a file the explorer already lists: nothing there to refresh.
        Ok(Ok(())) => {
            let _ = this.update(cx, |_, cx| cx.notify());
            true
        }
        Ok(Err(err)) => {
            let _ = this.update(cx, |this, cx| this.push_notice(err, Level::Error, cx));
            false
        }
        Err(_) => false,
    }
}

/// A place in `editor`'s file, anchored in its text; `None` for an untitled editor.
fn location_in(editor: &Entity<Editor>, offset: usize, cx: &mut App) -> Option<Location> {
    let path = editor.read(cx).path()?.to_owned();
    let anchor = editor.update(cx, |editor, _| editor.anchor(offset));
    Some(Location {
        path,
        offset,
        anchor: Some((editor.entity_id(), anchor)),
    })
}

/// The editor's file name, for notices: unlike the title, never with "(deleted)".
fn file_name_of(editor: &Editor) -> String {
    editor
        .path()
        .map_or_else(|| editor.title().to_string(), files::display_name)
}

/// The name Save As suggests: the file's own, or "Untitled-N" for a new one.
fn save_as_name(editor: &Editor) -> SharedString {
    file_name_of(editor).into()
}

/// `20000` as `20,000`.
fn group_thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut grouped = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// What makes two paths one file: the device and inode a path leads to, or, when it
/// doesn't exist (a tab whose file was deleted, a Save As target), its canonical spelling
/// (the folder resolved, the name kept). A file with hard links has its path instead, as
/// in VS Code: each link is a file of its own, which a rename or a save by another
/// program (writing a new file in its place) can part from the others at any time.
#[derive(Debug, PartialEq, Eq)]
enum FileIdentity {
    Inode(u64, u64),
    Path(PathBuf),
    Unknown,
}

impl FileIdentity {
    fn of(path: &Path) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.nlink() <= 1 {
                return Self::Inode(meta.dev(), meta.ino());
            }
            if let Ok(canonical) = path.canonicalize() {
                return Self::Path(canonical);
            }
        }
        path.parent()
            .and_then(|parent| parent.canonicalize().ok())
            .zip(path.file_name())
            .map_or(Self::Unknown, |(parent, name)| {
                Self::Path(parent.join(name))
            })
    }

    fn is_known(&self) -> bool {
        *self != Self::Unknown
    }
}

/// Where `path` went when `from` was renamed to `to`: itself renamed, or carried along
/// in a renamed folder. `None` when the rename doesn't touch it.
fn remapped(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    if path == from {
        return Some(to.to_owned());
    }
    path.strip_prefix(from).ok().map(|rest| to.join(rest))
}

/// Answers a quit the system asks for (vendor/gpui/KIL.md): `true` quits now; `false` holds
/// it until the editor window's Quit flow calls `cx.quit()` or `cx.cancel_quit()`.
pub fn should_quit(cx: &mut App) -> bool {
    let Some(workspace) = cx
        .windows()
        .iter()
        .find_map(AnyWindowHandle::downcast::<Workspace>)
    else {
        return true;
    };
    // An error means the window is gone, and there is nothing left to ask about.
    workspace.update(cx, Workspace::should_quit).unwrap_or(true)
}

/// Runs `Quit` in the editor window, for when another window (Settings) has focus.
pub fn quit_app(cx: &mut App) {
    quit_in_window(false, cx);
}

/// Restart to Update: quits as `quit_app` does, asking about unsaved files, and the new
/// Kiled opens once this one has installed it.
pub fn quit_to_update(cx: &mut App) {
    quit_in_window(true, cx);
}

/// Runs the Quit flow in the editor window once the current update is over: a menu action
/// is dispatched inside the active window's update, and a window can't be updated again
/// from inside its own.
fn quit_in_window(reopen: bool, cx: &mut App) {
    cx.defer(move |cx| {
        let workspace = cx
            .windows()
            .iter()
            .find_map(AnyWindowHandle::downcast::<Workspace>);
        if let Some(workspace) = workspace {
            let _ = workspace.update(cx, |this, window, cx| {
                window.activate_window();
                this.quit(reopen, window, cx);
            });
        } else {
            if reopen {
                update::reopen_on_quit(cx);
            }
            cx.quit();
        }
    });
}

/// Shows an error in the editor window's notices, for an app-level action that failed
/// (Keyboard Shortcuts… with a config folder that can't be written). Deferred like
/// `quit_in_window`; with no editor window it is only logged.
pub fn show_error(text: String, cx: &mut App) {
    cx.defer(move |cx| {
        let workspace = cx
            .windows()
            .iter()
            .find_map(AnyWindowHandle::downcast::<Workspace>);
        let shown = workspace.is_some_and(|workspace| {
            let text = text.clone();
            workspace
                .update(cx, |this, _, cx| this.push_notice(text, Level::Error, cx))
                .is_ok()
        });
        if !shown {
            log::error!("{text}");
        }
    });
}

/// Re-applies the config files in the editor window after the Settings window wrote one.
pub fn reload_config(cx: &mut App) {
    cx.defer(|cx| {
        for workspace in cx
            .windows()
            .iter()
            .filter_map(AnyWindowHandle::downcast::<Workspace>)
        {
            if let Err(err) = workspace.update(cx, |this, window, cx| {
                this.reload_config_if_changed(window, cx);
            }) {
                log::error!("reloading config: {err:#}");
            }
        }
    });
}

/// Opens files and folders handed to the app (Finder, `open -a Kiled`, the command line).
/// Deferred like `quit_in_window`: a menu or key action is dispatched inside the
/// workspace window's own update, which can't be updated again from inside itself.
pub fn open_in_window(paths: Vec<PathBuf>, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some(workspace) = cx
            .windows()
            .iter()
            .find_map(AnyWindowHandle::downcast::<Workspace>)
            && let Err(err) = workspace.update(cx, |this, window, cx| {
                window.activate_window();
                this.open_paths(paths, window, cx);
            })
        {
            log::error!("opening in window: {err:#}");
        }
    });
}

macro_rules! open_editor_handlers {
    ($($action:ident => $index:expr),* $(,)?) => {
        fn bind_open_editor(root: Stateful<gpui::Div>, cx: &mut Context<Workspace>) -> Stateful<gpui::Div> {
            root $(.on_action(cx.listener(|this, _: &$action, window, cx| {
                let index = ($index as usize).min(this.editors.len().saturating_sub(1));
                this.activate(index, window, cx);
            })))*
        }
    };
}

open_editor_handlers!(
    OpenEditor1 => 0, OpenEditor2 => 1, OpenEditor3 => 2, OpenEditor4 => 3, OpenEditor5 => 4,
    OpenEditor6 => 5, OpenEditor7 => 6, OpenEditor8 => 7, OpenEditor9 => usize::MAX,
);

/// Which of the commands that act on something have it now. Those that don't aren't
/// handled at all, so the menu bar shows them greyed out and their keys do nothing, rather
/// than running a command that silently does nothing.
#[expect(clippy::struct_excessive_bools, reason = "one flag per command")]
struct Targets {
    /// A tab in front: Save, Save As.
    active: bool,
    /// The tab in front has a file: Reveal in Finder, Copy Path.
    active_file: bool,
    /// ...and unsaved changes to drop: Revert File.
    revertible: bool,
    any_dirty: bool,
    any_clean: bool,
    tabs: usize,
    right_of_active: bool,
    closed: bool,
    back: bool,
    forward: bool,
}

impl Workspace {
    fn targets(&self, cx: &App) -> Targets {
        let active = self.active_editor().map(|editor| editor.read(cx));
        let active_file = active.is_some_and(|editor| editor.path().is_some());
        Targets {
            active: active.is_some(),
            active_file,
            revertible: active_file && active.is_some_and(Editor::is_dirty),
            any_dirty: self.editors.iter().any(|editor| editor.read(cx).is_dirty()),
            any_clean: self
                .editors
                .iter()
                .any(|editor| !editor.read(cx).is_dirty()),
            tabs: self.editors.len(),
            right_of_active: self
                .active
                .is_some_and(|active| active + 1 < self.editors.len()),
            closed: !self.closed.is_empty(),
            back: !self.back.is_empty(),
            forward: !self.forward.is_empty(),
        }
    }
}

/// The commands that act on something, each handled only while it has that.
fn bind_targeted(
    root: Stateful<gpui::Div>,
    targets: &Targets,
    cx: &mut Context<Workspace>,
) -> Stateful<gpui::Div> {
    root.when(targets.active, |root| {
        root.on_action(
            cx.listener(|this, _: &Save, window, cx| this.save_active(false, window, cx)),
        )
        .on_action(cx.listener(|this, _: &SaveAs, window, cx| this.save_active(true, window, cx)))
    })
    .when(targets.any_dirty, |root| {
        root.on_action(cx.listener(|this, _: &SaveAll, window, cx| this.save_all(window, cx)))
    })
    .when(targets.revertible, |root| {
        root.on_action(cx.listener(|this, _: &RevertFile, _, cx| this.revert_active(cx)))
    })
    .when(targets.active_file, |root| {
        root.on_action(cx.listener(|this, _: &RevealInFinder, _, cx| this.reveal_in_finder(cx)))
            .on_action(cx.listener(|this, _: &CopyPath, _, cx| this.copy_path(false, cx)))
            .on_action(cx.listener(|this, _: &CopyRelativePath, _, cx| this.copy_path(true, cx)))
    })
    .when(targets.tabs > 0, |root| {
        root.on_action(cx.listener(|this, _: &CloseAllEditors, window, cx| {
            let editors = this.editors.clone();
            this.confirm_unsaved(editors, window, cx, Workspace::remove_all);
        }))
    })
    .when(targets.tabs > 1, |root| {
        root.on_action(cx.listener(|this, _: &CloseOtherEditors, window, cx| {
            this.close_other_editors(window, cx);
        }))
        .on_action(cx.listener(|this, _: &NextEditor, window, cx| this.cycle(true, window, cx)))
        .on_action(
            cx.listener(|this, _: &PreviousEditor, window, cx| this.cycle(false, window, cx)),
        )
    })
    .when(targets.right_of_active, |root| {
        root.on_action(cx.listener(|this, _: &CloseEditorsToRight, window, cx| {
            this.close_editors_to_right(window, cx);
        }))
    })
    .when(targets.any_clean, |root| {
        root.on_action(cx.listener(|this, _: &CloseSavedEditors, window, cx| {
            this.close_saved_editors(window, cx);
        }))
    })
    .when(targets.closed, |root| {
        root.on_action(cx.listener(|this, _: &ReopenClosedEditor, window, cx| {
            this.reopen_closed(window, cx);
        }))
    })
    .when(targets.back, |root| {
        root.on_action(cx.listener(|this, _: &GoBack, window, cx| this.navigate(true, window, cx)))
    })
    .when(targets.forward, |root| {
        root.on_action(
            cx.listener(|this, _: &GoForward, window, cx| this.navigate(false, window, cx)),
        )
    })
}

fn bind_actions(
    root: Stateful<gpui::Div>,
    targets: &Targets,
    cx: &mut Context<Workspace>,
) -> Stateful<gpui::Div> {
    let root = bind_targeted(root, targets, cx)
        .on_action(cx.listener(Workspace::new_file))
        .on_action(cx.listener(Workspace::open))
        .on_action(cx.listener(|this, _: &CloseEditor, window, cx| {
            if let Some(index) = this.active {
                this.close_editor_at(index, window, cx);
            } else if this.should_close_window(window, cx) {
                // No tabs left: ⌘W closes the window, as in VS Code.
                window.remove_window();
            }
        }))
        .on_action(cx.listener(|this, _: &QuickOpen, window, cx| this.open_picker("", window, cx)))
        .on_action(
            cx.listener(|this, _: &CommandPalette, window, cx| this.open_picker(">", window, cx)),
        )
        .on_action(cx.listener(|this, _: &GoToLine, window, cx| this.open_picker(":", window, cx)))
        .on_action(
            cx.listener(|this, _: &ToggleSidebar, window, cx| this.toggle_sidebar(window, cx)),
        )
        .on_action(
            cx.listener(|this, _: &FocusExplorer, window, cx| this.focus_explorer(window, cx)),
        )
        .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.set_font_size(|size| size + 1., cx)))
        .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.set_font_size(|size| size - 1., cx)))
        .on_action(cx.listener(|this, _: &ResetZoom, _, cx| {
            let base = this.base_font_size;
            this.set_font_size(|_| base, cx);
        }))
        .on_action(cx.listener(|this, _: &DismissContextMenu, window, cx| {
            this.hide_context_menu(window, cx);
        }))
        .on_action(cx.listener(|this, _: &SelectNextMenuItem, _, cx| {
            this.step_context_menu(true, cx);
        }))
        .on_action(cx.listener(|this, _: &SelectPreviousMenuItem, _, cx| {
            this.step_context_menu(false, cx);
        }))
        .on_action(cx.listener(|this, _: &ConfirmMenuItem, window, cx| {
            this.confirm_context_menu(window, cx);
        }))
        .on_action(cx.listener(|this, _: &RestartLanguageServer, _, cx| {
            this.restart_language_server(cx);
        }))
        .on_action(cx.listener(|this, _: &crate::Quit, window, cx| this.quit(false, window, cx)));
    bind_open_editor(root, cx)
}

impl Workspace {
    fn render_sidebar(&self, chrome: Chrome, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.folder.as_ref().map(|folder| {
            folder
                .file_name()
                .map_or_else(
                    || abbreviate_home(folder),
                    |name| name.to_string_lossy().into_owned(),
                )
                .to_uppercase()
        });
        let body: AnyElement = if self.folder.is_some() {
            AnyView::from(self.tree.clone())
                .cached(
                    StyleRefinement::default()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col(),
                )
                .into_any_element()
        } else {
            keeps_focus(div())
                .px_3()
                .pt_2()
                .flex()
                .flex_col()
                .gap_2()
                .text_size(px(12.))
                .text_color(chrome.muted)
                .child("No folder open.")
                .child(
                    div()
                        .id("open-folder")
                        .h(px(28.))
                        .px_3()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .bg(chrome.accent)
                        .text_color(chrome.editor_bg)
                        .cursor_pointer()
                        .child("Open Folder…")
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.open(&Open, window, cx);
                        })),
                )
                .into_any_element()
        };
        div()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(chrome.sidebar_bg)
            .border_r_1()
            .border_color(chrome.divider)
            .child(title_strip("sidebar-titlebar").h(px(TOP_BAR)).flex_none())
            .children(header.map(|header| {
                keeps_focus(div())
                    .h(px(26.))
                    .px_3()
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(chrome.text)
                    .child(header)
            }))
            .child(body)
    }

    fn render_tabs(&self, chrome: Chrome, cx: &mut Context<Self>) -> impl IntoElement {
        let folders = tab_folders(
            &self
                .editors
                .iter()
                .map(|editor| {
                    let editor = editor.read(cx);
                    (editor.title(), editor.path().map(Path::to_owned))
                })
                .collect::<Vec<_>>(),
        );
        let tabs: Vec<AnyElement> = self
            .editors
            .iter()
            .enumerate()
            .map(|(index, editor)| {
                let folder = folders.get(index).cloned().flatten();
                self.tab(index, editor, folder, chrome, cx)
            })
            .collect();
        // The gaps between and around the tabs leave the keys with the editor.
        keeps_focus(div().id("tab-bar"))
            .h(px(TOP_BAR))
            .flex_none()
            .flex()
            .bg(chrome.bar_bg)
            .when(!self.sidebar, |bar| {
                bar.child(
                    title_strip("tab-bar-lights")
                        .w(px(TRAFFIC_LIGHTS))
                        .h_full()
                        .flex_none()
                        .border_b_1()
                        .border_color(chrome.divider),
                )
            })
            .child(
                div()
                    .id("tabs")
                    .h_full()
                    .flex()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .children(tabs),
            )
            .child(
                title_strip("tab-bar-empty")
                    .flex_1()
                    .h_full()
                    .border_b_1()
                    .border_color(chrome.divider),
            )
    }

    /// One editor's tab. Every tab paints a solid background of its own; the active one
    /// is the editor's surface and carries no bottom border, so it runs into the editor
    /// below instead of being cut off from it.
    fn tab(
        &self,
        index: usize,
        editor: &Entity<Editor>,
        folder: Option<SharedString>,
        chrome: Chrome,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (title, dirty, path) = {
            let editor = editor.read(cx);
            let path: Option<SharedString> =
                editor.path().map(|path| path.display().to_string().into());
            (editor.title(), editor.is_dirty(), path)
        };
        let active = Some(index) == self.active;
        let close = Self::close_button(index, dirty, active, chrome, cx);
        div()
            .id(("tab", index))
            .group("tab")
            .relative()
            .h_full()
            .min_w(px(110.))
            .max_w(px(200.))
            .pl_3()
            .pr_2()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .border_r_1()
            .border_color(chrome.divider)
            .text_size(px(12.5))
            .cursor_pointer()
            .when(active, |tab| {
                tab.bg(chrome.editor_bg).text_color(chrome.text)
            })
            .when(!active, |tab| {
                tab.bg(chrome.tab_bg)
                    .border_b_1()
                    .text_color(chrome.muted)
                    .hover(|style| style.bg(chrome.tab_hover_bg).text_color(chrome.text))
            })
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    this.close_editor_at(index, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    // Keeps the menu's focus: without it, the window's own focusable
                    // element takes focus back after this handler runs.
                    window.prevent_default();
                    this.show_tab_menu(index, event.position, window, cx);
                }),
            )
            // Control-click is the Mac's right-click.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if event.modifiers.control {
                        window.prevent_default();
                        this.show_tab_menu(index, event.position, window, cx);
                    }
                }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if !file_tree::is_control_click(event) {
                    this.activate(index, window, cx);
                }
            }))
            .when_some(path, |tab, path| {
                tab.tooltip(move |_, cx| cx.new(|_| Tooltip(path.clone())).into())
            })
            .when(active, |tab| {
                tab.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(2.))
                        .bg(chrome.accent),
                )
            })
            .child(div().min_w_0().truncate().child(title))
            .when_some(folder, |tab, folder| {
                tab.child(
                    div()
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(chrome.muted)
                        // Full contrast on a hovered tab, as its title has.
                        .group_hover("tab", |style| style.text_color(chrome.text))
                        .child(folder),
                )
            })
            .child(close)
            .into_any_element()
    }

    /// A tab's ×; a click closes the tab. An unsaved file shows a dot instead, which
    /// gives way to the × while the pointer is over the tab, as does the × of a tab
    /// that is neither active nor unsaved.
    fn close_button(
        index: usize,
        dirty: bool,
        active: bool,
        chrome: Chrome,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let resting = active && !dirty;
        div()
            .id(("close-tab", index))
            .relative()
            .flex_none()
            .size(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .text_size(px(12.))
            .text_color(chrome.muted)
            .hover(|style| style.bg(chrome.hover).text_color(chrome.text))
            .child(
                div()
                    .when(!resting, |cross| {
                        cross
                            .opacity(0.)
                            .group_hover("tab", |style| style.opacity(1.))
                    })
                    .child("×"),
            )
            .when(dirty, |button| {
                button.child(
                    div()
                        .absolute()
                        .left(px(4.))
                        .top(px(4.))
                        .size(px(8.))
                        .rounded_full()
                        .bg(chrome.muted)
                        .group_hover("tab", |style| style.opacity(0.)),
                )
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.close_editor_at(index, window, cx);
            }))
    }

    fn render_status(&self, chrome: Chrome, cx: &mut Context<Self>) -> impl IntoElement {
        let mut left: Vec<AnyElement> = Vec::new();
        let mut right: Vec<AnyElement> = Vec::new();
        if let Some(entity) = self.active_editor() {
            let editor = entity.read(cx);
            left.push(problems(editor.problem_counts(), entity.clone(), chrome));
            if let Some((status, failed)) = editor
                .server
                .and_then(|server| self.lsp.read(cx).status(server))
            {
                left.push(
                    div()
                        .max_w(px(520.))
                        .truncate()
                        .text_color(if failed { chrome.failure } else { chrome.muted })
                        .child(status)
                        .into_any_element(),
                );
            }
            if let Some(message) = &editor.message {
                left.push(
                    div()
                        .text_color(chrome.text)
                        .child(message.clone())
                        .into_any_element(),
                );
            }
            let (line, column) = editor.cursor_position();
            let selections = editor.document().selections();
            let selected = selections.primary().range().len();
            let position = match (selections.len(), selected) {
                (1, 0) => format!("Ln {line}, Col {column}"),
                (1, selected) => format!("Ln {line}, Col {column} ({selected} selected)"),
                (count, _) => format!("Ln {line}, Col {column} ({count} selections)"),
            };
            let document = editor.document();
            right.push(div().child(position).into_any_element());
            right.push(div().child(document.indent().label()).into_any_element());
            right.push(
                div()
                    .child(document.line_ending().label())
                    .into_any_element(),
            );
            right.push(
                div()
                    .child(
                        editor
                            .language()
                            .map_or("Plain Text", |language| language.name),
                    )
                    .into_any_element(),
            );
        }
        keeps_focus(div())
            .debug_selector(|| "status-bar".to_owned())
            .h(px(STATUS_BAR))
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .bg(chrome.bar_bg)
            .border_t_1()
            .border_color(chrome.divider)
            .text_size(px(11.5))
            .text_color(chrome.muted)
            .child(div().flex().items_center().gap_4().min_w_0().children(left))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_4()
                    .children(right),
            )
    }

    /// The open right-click menu over a full-window layer: a click outside the menu
    /// closes it, and while it is open the layer owns the keys, so Escape closes it too.
    fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.context_menu.as_ref()?;
        Some(
            div()
                .id("context-menu-layer")
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .key_context("ContextMenu")
                .track_focus(&self.context_menu_focus)
                // Nothing under the menu sees the pointer: not hover, and not the release of
                // the control-click that opened it.
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.hide_context_menu(window, cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, window, cx| this.hide_context_menu(window, cx)),
                )
                .child(context_menu_popover(menu, cx))
                .into_any_element(),
        )
    }

    fn render_empty(chrome: Chrome, cx: &App) -> impl IntoElement {
        // Resolved when the config was applied: no reading keymap.toml while drawing.
        let table = config::keymap_table(cx);
        let row = |command: Command| {
            let keys = keymap::keys_for(table, command)
                .first()
                .map(|keys| keymap::display(keys))
                .unwrap_or_default();
            div()
                .w(px(300.))
                .flex()
                .justify_between()
                .child(div().text_color(chrome.muted).child(command.title()))
                .child(div().text_color(chrome.text).child(keys))
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .text_size(px(13.))
            .child(
                div()
                    .pb_4()
                    .text_size(px(28.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(chrome.muted.opacity(0.6))
                    .child("Kiled"),
            )
            .child(row(Command::Open))
            .child(row(Command::QuickOpen))
            .child(row(Command::Palette))
            .child(row(Command::NewFile))
            .child(row(Command::ToggleSidebar))
    }
}

/// For tabs that share a name, the folder holding each, so that two `mod.rs` tell apart.
fn tab_folders(tabs: &[(SharedString, Option<PathBuf>)]) -> Vec<Option<SharedString>> {
    tabs.iter()
        .map(|(title, path)| {
            let shared = tabs.iter().filter(|(other, _)| other == title).count() > 1;
            shared
                .then(|| path.as_deref()?.parent()?.file_name())
                .flatten()
                .map(|folder| folder.to_string_lossy().into_owned().into())
        })
        .collect()
}

/// A tab's file, in full, under the pointer.
struct Tooltip(SharedString);

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>();
        // Below the pointer rather than under it.
        div().pt_5().child(
            div()
                .debug_selector(|| "tooltip".to_owned())
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(theme.divider)
                .bg(theme.popover_bg)
                .shadow_md()
                .text_size(px(12.))
                .text_color(theme.chrome_text)
                .child(self.0.clone()),
        )
    }
}

/// Errors and warnings in the active file; a click goes to the next one.
fn problems(
    (errors, warnings): (usize, usize),
    editor: Entity<Editor>,
    chrome: Chrome,
) -> AnyElement {
    let count = |count: usize, symbol: &str, color: Hsla| {
        div()
            .text_color(if count > 0 { color } else { chrome.muted })
            .child(format!("{symbol} {count}"))
    };
    div()
        .id("problems")
        .flex()
        .gap_2()
        .cursor_pointer()
        .child(count(errors, "⊗", chrome.failure))
        .child(count(warnings, "⚠", chrome.warning))
        // Sent to the editor itself: an action dispatched from here would start wherever the
        // focus is, and may never reach it.
        .on_click(move |_: &ClickEvent, window, cx| {
            editor.update(cx, |editor, cx| editor.next_problem(window, cx));
            window.focus(&editor.focus_handle(cx));
        })
        .into_any_element()
}

/// The part of the top bar that is the window's title bar: a double-click there does what
/// System Settings ▸ Desktop & Dock says a title-bar double-click does.
fn title_strip(id: &'static str) -> Stateful<gpui::Div> {
    keeps_focus(div().id(id)).on_click(|event: &ClickEvent, window, _| {
        if event.click_count() == 2 {
            window.titlebar_double_click();
        }
    })
}

/// Window chrome that can't take the keys: a press on it leaves the focus where it was,
/// rather than letting the window's root take it from the editor.
fn keeps_focus<E: InteractiveElement>(element: E) -> E {
    element.on_any_mouse_down(|_, window, _| window.prevent_default())
}

/// Draws the open context menu at its position, above everything else in the window.
fn context_menu_popover(menu: &ContextMenu, cx: &mut Context<Workspace>) -> AnyElement {
    let colors = MenuColors::of(cx.global::<Theme>());
    let body = div()
        .id("context-menu")
        .debug_selector(|| "context-menu".to_owned())
        .w(px(MENU_WIDTH))
        .p_1()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.bg)
        .shadow_lg()
        .text_size(px(12.5))
        // The pointer leaving takes the highlight with it: Enter then runs nothing it left.
        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
            if !hovered {
                this.unhighlight_context_menu(cx);
            }
        }))
        // Clicks land on the rows, not on the dismiss layer behind the menu.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .children(
            menu.items
                .iter()
                .enumerate()
                .map(|(index, item)| match item {
                    MenuItem::Separator => {
                        div().h(px(1.)).my_1().bg(colors.border).into_any_element()
                    }
                    MenuItem::Action {
                        label,
                        enabled,
                        action,
                    } => {
                        let action = action.clone();
                        let enabled = *enabled;
                        // One highlight for keys and pointer alike: a hover style of its
                        // own would light a second row once ↑/↓ moved away from it.
                        let highlighted = enabled && menu.highlighted == Some(index);
                        div()
                            .id(("context-menu-item", index))
                            .debug_selector(move || format!("context-menu-item-{index}"))
                            .h(px(MENU_ROW_HEIGHT))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded_sm()
                            .text_color(if enabled { colors.text } else { colors.muted })
                            .when(highlighted, |row| row.bg(colors.selected))
                            .when(enabled, |row| {
                                row.cursor_pointer().on_mouse_move(cx.listener(
                                    move |this, _: &MouseMoveEvent, _, cx| {
                                        this.highlight_context_menu(index, cx);
                                    },
                                ))
                            })
                            .child(*label)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.hide_context_menu(window, cx);
                                if enabled {
                                    this.run_menu_action(action.clone(), window, cx);
                                }
                            }))
                            .into_any_element()
                    }
                }),
        );
    anchored()
        .position(menu.position)
        .child(body)
        .into_any_element()
}

impl Workspace {
    /// The window's title ("file — folder") and edited mark, set when they change.
    fn sync_titlebar(&mut self, window: &mut Window, cx: &App) {
        let folder_name = |folder: &PathBuf| files::display_name(folder);
        let title: SharedString = match (self.active_editor(), &self.folder) {
            (Some(editor), Some(folder)) => {
                format!("{} — {}", editor.read(cx).title(), folder_name(folder)).into()
            }
            (Some(editor), None) => editor.read(cx).title(),
            (None, Some(folder)) => folder_name(folder).into(),
            (None, None) => "Kiled".into(),
        };
        let edited = self.editors.iter().any(|editor| editor.read(cx).is_dirty());
        let titlebar = TitleBar { title, edited };
        if titlebar.title != self.titlebar.title {
            window.set_window_title(&titlebar.title);
        }
        if titlebar.edited != self.titlebar.edited {
            window.set_window_edited(titlebar.edited);
        }
        self.titlebar = titlebar;
    }
}

impl Workspace {
    /// The notices, newest at the bottom, over the editor's bottom right corner: clear of
    /// the find bar at its top, and above the status bar.
    fn render_notices(&self, chrome: Chrome, cx: &mut Context<Self>) -> Stateful<gpui::Div> {
        keeps_focus(div().id("notices"))
            .absolute()
            .bottom(px(STATUS_BAR + 10.))
            .right(px(20.))
            .max_w(px(460.))
            .flex()
            .flex_col()
            .gap_2()
            .occlude()
            .children(self.notices.iter().map(|notice| {
                let id = notice.id;
                let color = match notice.level {
                    Level::Info => chrome.accent,
                    Level::Warning => chrome.warning,
                    Level::Error => chrome.failure,
                };
                div()
                    .debug_selector(move || format!("notice-{id}"))
                    .flex()
                    .rounded_md()
                    .overflow_hidden()
                    .bg(chrome.banner)
                    .border_1()
                    .border_color(chrome.divider)
                    .text_size(px(12.))
                    .text_color(chrome.text)
                    .child(div().w(px(3.)).flex_none().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pl_3()
                            .py_2()
                            .child(notice.text.clone()),
                    )
                    .child(
                        div()
                            .id(("dismiss-notice", id))
                            .debug_selector(move || format!("dismiss-notice-{id}"))
                            .flex_none()
                            .m_1()
                            .size(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(chrome.muted)
                            .hover(|style| style.bg(chrome.hover).text_color(chrome.text))
                            .child("×")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.dismiss_notice(id, cx);
                            })),
                    )
            }))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.drawn {
            self.drawn = true;
            if let Some(launched) = crate::LAUNCHED.get() {
                log::info!("first frame {:?} after launch", launched.elapsed());
            }
        }
        self.sync_titlebar(window, cx);
        let chrome = Chrome::of(cx.global::<Theme>());
        let content: AnyElement = match self.active_editor() {
            Some(editor) => AnyView::from(editor.clone())
                .cached(StyleRefinement::default().size_full())
                .into_any_element(),
            None => Self::render_empty(chrome, cx).into_any_element(),
        };
        let notices = (!self.notices.is_empty()).then(|| self.render_notices(chrome, cx));
        let picker = self.picker.clone().map(|picker| {
            div()
                .absolute()
                .top(px(TOP_BAR + 6.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(picker)
        });
        let root = div()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus_handle);
        let targets = self.targets(cx);
        bind_actions(root, &targets, cx)
            // Files or a folder dropped anywhere on the window open as Finder handing
            // them over does (DESIGN.md A1).
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.open_paths(paths.paths().to_vec(), window, cx);
            }))
            .relative()
            .size_full()
            .flex()
            .text_color(chrome.text)
            .when(self.sidebar, |root| {
                root.child(self.render_sidebar(chrome, cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(chrome.editor_bg)
                    .child(self.render_tabs(chrome, cx))
                    .child(div().flex_1().min_h_0().child(content))
                    .child(self.render_status(chrome, cx)),
            )
            .children(picker)
            .children(notices)
            .children(self.render_context_menu(cx))
    }
}

#[cfg(test)]
mod tests {
    use gpui::{QuitCalls, TestAppContext, VisualTestContext};

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-ws-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "hello\n").unwrap();
        dir
    }

    fn workspace(
        launch: Launch,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_global(Settings::default());
            crate::register_app_actions(cx);
            cx.bind_keys(keymap::bindings(&keymap::resolve(None).0));
            cx.bind_keys(crate::editor::bindings());
            cx.bind_keys(crate::text_field::bindings());
            cx.bind_keys(crate::picker::bindings());
            cx.bind_keys(crate::file_tree::bindings());
            cx.bind_keys(bindings());
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::new(launch, None, Vec::new(), window, cx));
        cx.run_until_parked();
        (workspace, cx)
    }

    #[gpui::test]
    fn quick_open_should_open_a_file_by_fuzzy_name(cx: &mut TestAppContext) {
        let dir = scratch("quick-open");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                sidebar: true,
                ..Launch::default()
            },
            cx,
        );
        cx.simulate_keystrokes("cmd-p");
        cx.simulate_input("mainrs");
        cx.simulate_keystrokes("enter");
        let opened = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
        });
        assert_eq!(opened, Some(dir.join("src/main.rs")));
    }

    #[gpui::test]
    fn keyboard_shortcuts_should_open_keymap_toml(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(Launch::default(), cx);
        cx.simulate_keystrokes("cmd-k cmd-s");
        cx.run_until_parked();
        let opened = workspace.read_with(cx, |this, cx| {
            this.active_editor().and_then(|editor| {
                editor
                    .read(cx)
                    .path()
                    .and_then(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
            })
        });
        assert_eq!(opened.as_deref(), Some("keymap.toml"));
    }

    #[gpui::test]
    fn a_typed_path_should_open_a_file_outside_the_folder(cx: &mut TestAppContext) {
        let dir = scratch("typed-path");
        let outside = scratch("typed-path-outside").join("notes.txt");
        let (workspace, cx) = workspace(Launch::default(), cx);
        let opened = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                this.active_editor()
                    .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
            })
        };
        // With no folder open, and from the command palette's `>`.
        cx.simulate_keystrokes("cmd-shift-p");
        cx.simulate_input(&outside.to_string_lossy());
        cx.simulate_keystrokes("enter");
        let from_palette = opened(cx);
        workspace.update_in(cx, |this, window, cx| {
            this.open_paths(vec![dir.clone()], window, cx);
        });
        cx.simulate_keystrokes("cmd-p");
        cx.simulate_input(&dir.join("src/main.rs").to_string_lossy());
        cx.simulate_keystrokes("enter");
        assert_eq!(
            [from_palette, opened(cx)],
            [
                Some(outside.canonicalize().unwrap()),
                Some(dir.join("src/main.rs").canonicalize().unwrap())
            ]
        );
    }

    #[gpui::test]
    fn a_partial_path_should_offer_the_file_under_it(cx: &mut TestAppContext) {
        let dir = scratch("partial-path");
        let (workspace, cx) = workspace(Launch::default(), cx);
        cx.simulate_keystrokes("cmd-p");
        cx.simulate_input(&format!("{}/src/mai", dir.display()));
        cx.simulate_keystrokes("enter");
        let opened = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
        });
        assert_eq!(opened, Some(dir.join("src/main.rs")));
    }

    #[gpui::test]
    fn a_partial_path_should_complete_a_folder_then_offer_its_files(cx: &mut TestAppContext) {
        let dir = scratch("partial-folder");
        let (workspace, cx) = workspace(Launch::default(), cx);
        cx.simulate_keystrokes("cmd-p");
        cx.simulate_input(&format!("{}/sr", dir.display()));
        cx.simulate_keystrokes("enter");
        cx.simulate_input("mai");
        cx.simulate_keystrokes("enter");
        let opened = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
        });
        assert_eq!(opened, Some(dir.join("src/main.rs")));
    }

    #[gpui::test]
    fn a_tab_should_show_its_path_under_the_pointer(cx: &mut TestAppContext) {
        let dir = scratch("tab-tooltip");
        let (_, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: dir.join("notes.txt"),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        let tab = gpui::point(px(TRAFFIC_LIGHTS + 20.), px(TOP_BAR / 2.));
        cx.simulate_mouse_move(tab, None, gpui::Modifiers::none());
        let before = cx.debug_bounds("tooltip");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(
            (before.is_some(), cx.debug_bounds("tooltip").is_some()),
            (false, true)
        );
    }

    #[gpui::test]
    fn the_command_palette_should_run_an_editor_command(cx: &mut TestAppContext) {
        let dir = scratch("palette");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                files: vec![SavedFile {
                    path: dir.join("src/main.rs"),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        cx.simulate_keystrokes("cmd-shift-p");
        cx.simulate_input("toggle line comment");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let text = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .map(|editor| editor.read(cx).document().rope().to_string())
        });
        assert_eq!(text.as_deref(), Some("// fn main() {}\n"));
    }

    #[gpui::test]
    fn saving_should_write_the_file_and_make_it_clean(cx: &mut TestAppContext) {
        let dir = scratch("save");
        let file = dir.join("notes.txt");
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: file.clone(),
                    line: 1,
                    column: 6,
                }],
                ..Launch::default()
            },
            cx,
        );
        cx.simulate_input(" world");
        cx.simulate_keystrokes("cmd-s");
        cx.run_until_parked();
        let dirty = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .map(|editor| editor.read(cx).is_dirty())
        });
        assert_eq!(
            (std::fs::read_to_string(&file).unwrap(), dirty),
            ("hello world\n".to_owned(), Some(false))
        );
    }

    #[gpui::test]
    fn closing_a_dirty_editor_should_ask_and_keep_it_on_cancel(cx: &mut TestAppContext) {
        let dir = scratch("close");
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: dir.join("notes.txt"),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        cx.simulate_input("x");
        cx.simulate_keystrokes("cmd-w");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let open = workspace.read_with(cx, |this, _| this.editors.len());
        cx.simulate_keystrokes("cmd-w");
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();
        let after = workspace.read_with(cx, |this, _| this.editors.len());
        assert_eq!(
            (
                open,
                after,
                std::fs::read_to_string(dir.join("notes.txt")).unwrap()
            ),
            (1, 0, "hello\n".to_owned())
        );
    }

    #[gpui::test]
    fn saving_an_untitled_file_should_ask_for_a_name_and_take_its_language(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("untitled");
        let target = dir.join("new.rs");
        let (workspace, cx) = workspace(Launch::default(), cx);
        cx.simulate_keystrokes("cmd-n");
        cx.simulate_input("fn x() {}");
        cx.simulate_keystrokes("cmd-s");
        cx.run_until_parked();
        let asked = cx.did_prompt_for_new_path();
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        let (path, language, dirty) = workspace.read_with(cx, |this, cx| {
            let editor = this.active_editor().unwrap().read(cx);
            (
                editor.path().map(Path::to_owned),
                editor.language().map(|language| language.name),
                editor.is_dirty(),
            )
        });
        let written = std::fs::read_to_string(&target).unwrap();
        assert_eq!(
            (asked, path, language, dirty, written),
            (
                true,
                Some(target),
                Some("Rust"),
                false,
                "fn x() {}".to_owned()
            )
        );
    }

    #[gpui::test]
    fn opening_a_folder_and_a_file_together_should_keep_the_file_open(cx: &mut TestAppContext) {
        let dir = scratch("folder-and-file");
        let other = scratch("folder-and-file-other");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(other),
                ..Launch::default()
            },
            cx,
        );
        workspace.update_in(cx, |this, window, cx| {
            this.open_paths(vec![dir.clone(), dir.join("notes.txt")], window, cx);
        });
        cx.run_until_parked();
        let (folder, open) = workspace.read_with(cx, |this, cx| {
            (
                this.folder.clone(),
                this.editors
                    .iter()
                    .filter_map(|editor| editor.read(cx).path().map(Path::to_owned))
                    .collect::<Vec<_>>(),
            )
        });
        assert_eq!(
            (folder, open),
            (Some(dir.clone()), vec![dir.join("notes.txt")])
        );
    }

    #[gpui::test]
    fn a_clean_file_changed_on_disk_should_reload_when_the_window_is_back(cx: &mut TestAppContext) {
        let dir = scratch("reload");
        let file = dir.join("notes.txt");
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: file.clone(),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file, "changed elsewhere\n").unwrap();
        workspace.update_in(cx, Workspace::on_activated);
        cx.run_until_parked();
        let text = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .map(|editor| editor.read(cx).document().rope().to_string())
        });
        assert_eq!(text.as_deref(), Some("changed elsewhere\n"));
    }

    #[test]
    fn tabs_with_the_same_name_should_show_their_folders() {
        let tab = |path: &str| {
            let name = Path::new(path).file_name().unwrap().to_string_lossy();
            (
                SharedString::from(name.into_owned()),
                Some(PathBuf::from(path)),
            )
        };
        assert_eq!(
            tab_folders(&[
                tab("/p/lsp/mod.rs"),
                tab("/p/editor/mod.rs"),
                tab("/p/main.rs")
            ]),
            vec![Some("lsp".into()), Some("editor".into()), None]
        );
    }

    #[gpui::test]
    fn quick_open_should_say_the_folder_is_being_listed_and_fill_in(cx: &mut TestAppContext) {
        let dir = scratch("listing");
        let (workspace, cx) = workspace(Launch::default(), cx);
        workspace.update_in(cx, |this, window, cx| {
            this.open_paths(vec![dir.clone()], window, cx);
            this.open_picker("", window, cx);
        });
        let files = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                let files = this.picker.as_ref().unwrap().read(cx).files().clone();
                (files.folder, files.listing, files.project.len())
            })
        };
        let while_listing = files(cx);
        cx.run_until_parked();
        assert_eq!(
            (while_listing, files(cx)),
            ((true, true, 0), (true, false, 2))
        );
    }

    #[gpui::test]
    fn quick_open_should_offer_the_previous_file_first(cx: &mut TestAppContext) {
        let dir = scratch("recent");
        let file = |name: &str| SavedFile {
            path: dir.join(name),
            line: 1,
            column: 1,
        };
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                files: vec![file("notes.txt"), file("src/main.rs")],
                active: 0,
                sidebar: true,
            },
            cx,
        );
        let active = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                this.active_editor()
                    .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
            })
        };
        cx.simulate_keystrokes("cmd-p enter");
        cx.run_until_parked();
        let first = active(cx);
        cx.simulate_keystrokes("cmd-p enter");
        cx.run_until_parked();
        assert_eq!(
            (first, active(cx)),
            (Some(dir.join("src/main.rs")), Some(dir.join("notes.txt")))
        );
    }

    #[gpui::test]
    fn cmd_p_again_should_step_down_the_list(cx: &mut TestAppContext) {
        let dir = scratch("step");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                sidebar: true,
                ..Launch::default()
            },
            cx,
        );
        // The folder's files in order: notes.txt, then src/main.rs.
        cx.simulate_keystrokes("cmd-p cmd-p enter");
        cx.run_until_parked();
        let opened = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
        });
        assert_eq!(opened, Some(dir.join("src/main.rs")));
    }

    #[gpui::test]
    fn escape_in_the_explorer_should_give_the_editor_the_keys_back(cx: &mut TestAppContext) {
        let dir = scratch("escape");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                files: vec![SavedFile {
                    path: dir.join("notes.txt"),
                    line: 1,
                    column: 1,
                }],
                sidebar: true,
                ..Launch::default()
            },
            cx,
        );
        let focused = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, |this, window, cx| {
                (
                    this.tree.focus_handle(cx).is_focused(window),
                    this.active_editor()
                        .is_some_and(|editor| editor.focus_handle(cx).is_focused(window)),
                )
            })
        };
        cx.simulate_keystrokes("cmd-shift-e");
        let in_tree = focused(cx);
        cx.simulate_keystrokes("escape");
        assert_eq!((in_tree, focused(cx)), ((true, false), (false, true)));
    }

    #[gpui::test]
    fn revert_file_should_take_the_disk_text_and_undo_bring_the_edit_back(cx: &mut TestAppContext) {
        let dir = scratch("revert");
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: dir.join("notes.txt"),
                    line: 1,
                    column: 6,
                }],
                ..Launch::default()
            },
            cx,
        );
        let state = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                let editor = this.active_editor().unwrap().read(cx);
                (editor.document().rope().to_string(), editor.is_dirty())
            })
        };
        cx.simulate_input(" world");
        cx.dispatch_action(RevertFile);
        let reverted = state(cx);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(
            (reverted, state(cx)),
            (
                ("hello\n".to_owned(), false),
                ("hello world\n".to_owned(), true)
            )
        );
    }

    #[gpui::test]
    fn saving_over_a_file_changed_on_disk_can_reload_it_instead(cx: &mut TestAppContext) {
        let dir = scratch("reload-instead");
        let file = dir.join("notes.txt");
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: file.clone(),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        cx.simulate_input("x");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file, "changed elsewhere\n").unwrap();
        cx.simulate_keystrokes("cmd-s");
        cx.simulate_prompt_answer("Reload from Disk");
        cx.run_until_parked();
        let (text, dirty) = workspace.read_with(cx, |this, cx| {
            let editor = this.active_editor().unwrap().read(cx);
            (editor.document().rope().to_string(), editor.is_dirty())
        });
        assert_eq!(
            (text, dirty, std::fs::read_to_string(&file).unwrap()),
            (
                "changed elsewhere\n".to_owned(),
                false,
                "changed elsewhere\n".to_owned()
            )
        );
    }

    fn three_files(name: &str) -> (PathBuf, Vec<SavedFile>) {
        let dir = scratch(name);
        std::fs::write(dir.join("extra.txt"), "extra\n").unwrap();
        let file = |path: PathBuf| SavedFile {
            path,
            line: 1,
            column: 1,
        };
        let files = vec![
            file(dir.join("notes.txt")),
            file(dir.join("src/main.rs")),
            file(dir.join("extra.txt")),
        ];
        (dir, files)
    }

    fn open_paths(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<PathBuf> {
        workspace.read_with(cx, |this, cx| {
            this.editors
                .iter()
                .filter_map(|editor| editor.read(cx).path().map(Path::to_owned))
                .collect()
        })
    }

    #[gpui::test]
    fn close_other_editors_should_keep_only_the_active_editor(cx: &mut TestAppContext) {
        let (dir, files) = three_files("close-others");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                files,
                active: 1,
                sidebar: true,
            },
            cx,
        );
        cx.dispatch_action(CloseOtherEditors);
        cx.run_until_parked();
        let active = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .and_then(|editor| editor.read(cx).path().map(Path::to_owned))
        });
        assert_eq!(
            (open_paths(&workspace, cx), active),
            (vec![dir.join("src/main.rs")], Some(dir.join("src/main.rs")))
        );
    }

    #[gpui::test]
    fn close_editors_to_the_right_should_keep_the_active_and_left_editors(cx: &mut TestAppContext) {
        let (dir, files) = three_files("close-right");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                files,
                active: 1,
                sidebar: true,
            },
            cx,
        );
        cx.dispatch_action(CloseEditorsToRight);
        cx.run_until_parked();
        assert_eq!(
            open_paths(&workspace, cx),
            vec![dir.join("notes.txt"), dir.join("src/main.rs")]
        );
    }

    #[gpui::test]
    fn close_saved_editors_should_keep_dirty_editors_open(cx: &mut TestAppContext) {
        let (dir, files) = three_files("close-saved");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                files,
                active: 0,
                sidebar: true,
            },
            cx,
        );
        cx.simulate_input("x");
        cx.dispatch_action(CloseSavedEditors);
        cx.run_until_parked();
        let dirty = workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .map(|editor| editor.read(cx).is_dirty())
        });
        assert_eq!(
            (open_paths(&workspace, cx), dirty),
            (vec![dir.join("notes.txt")], Some(true))
        );
    }

    #[gpui::test]
    fn a_right_click_on_a_tab_should_copy_its_path(cx: &mut TestAppContext) {
        let dir = scratch("tab-menu");
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: dir.join("notes.txt"),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        let tab = gpui::point(px(TRAFFIC_LIGHTS + 20.), px(TOP_BAR / 2.));
        cx.simulate_mouse_down(tab, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(tab, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("context-menu").is_some());
        // Close(0), Close Others(1), Close to the Right(2), Close Saved(3), Close All(4),
        // separator(5), Copy Path(6), Copy Relative Path(7), Reveal in Finder(8).
        let copy_path = cx.debug_bounds("context-menu-item-6").unwrap();
        cx.simulate_click(copy_path.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let closed = workspace.read_with(cx, |this, _| this.context_menu.is_none());
        assert!(closed);
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some(dir.join("notes.txt").to_str().unwrap())
        );
    }

    #[gpui::test]
    fn a_right_click_on_a_tree_file_should_copy_its_path(cx: &mut TestAppContext) {
        let dir = scratch("tree-menu");
        let (_, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                sidebar: true,
                ..Launch::default()
            },
            cx,
        );
        // The second row is notes.txt; the first is the src folder.
        let row = cx.debug_bounds("tree-row-1").expect("notes.txt row");
        let point = gpui::point(row.center().x, row.center().y);
        cx.simulate_mouse_down(point, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(point, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("context-menu").is_some());
        // Open(0), separator(1), Copy Path(2), Copy Relative Path(3), Reveal in Finder(4),
        // separator(5), Rename(6), Move to Trash(7).
        let copy_path = cx.debug_bounds("context-menu-item-2").unwrap();
        cx.simulate_click(copy_path.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some(dir.join("notes.txt").to_str().unwrap())
        );
    }

    #[gpui::test]
    fn a_right_click_on_a_tree_folder_should_start_a_new_file(cx: &mut TestAppContext) {
        let dir = scratch("tree-menu-create");
        let (_, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                sidebar: true,
                ..Launch::default()
            },
            cx,
        );
        let row = cx.debug_bounds("tree-row-0").expect("src folder row");
        let point = gpui::point(row.center().x, row.center().y);
        cx.simulate_mouse_down(point, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(point, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("context-menu").is_some());
        // New File…(0) is the first item.
        let new_file = cx.debug_bounds("context-menu-item-0").unwrap();
        cx.simulate_click(new_file.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_input("created.rs");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(dir.join("src/created.rs").exists());
    }

    #[gpui::test]
    fn a_right_click_in_the_editor_should_copy_the_line(cx: &mut TestAppContext) {
        let dir = scratch("editor-menu");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                files: vec![SavedFile {
                    path: dir.join("src/main.rs"),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        // On the line itself: a right click moves the caret there, as in VS Code.
        let line = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_editor()
                .unwrap()
                .read(cx)
                .point_of(0)
                .unwrap()
        });
        let point = gpui::point(line.x + px(20.), line.y + px(4.));
        cx.simulate_mouse_down(point, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(point, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("context-menu").is_some());
        // Cut(0), Copy(1), Paste(2), separator(3), Select All(4).
        let copy = cx.debug_bounds("context-menu-item-1").unwrap();
        cx.simulate_click(copy.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("fn main() {}\n"));
    }

    #[gpui::test]
    fn the_context_menu_should_close_on_escape(cx: &mut TestAppContext) {
        let dir = scratch("menu-escape");
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: dir.join("notes.txt"),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        let tab = gpui::point(px(TRAFFIC_LIGHTS + 20.), px(TOP_BAR / 2.));
        cx.simulate_mouse_down(tab, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(tab, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("context-menu").is_some());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        let closed = workspace.read_with(cx, |this, _| this.context_menu.is_none());
        assert!(closed);
    }

    /// A workspace with `notes.txt` open and a store, so what it writes can be read back.
    fn workspace_with_store<'a>(
        dir: &Path,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext, Store) {
        let store = Store::at(&dir.join("state"));
        let (workspace, cx) = workspace(Launch::default(), cx);
        let saved = store.clone();
        workspace.update_in(cx, |this, window, cx| {
            this.store = Some(saved);
            this.open_path(&dir.join("notes.txt"), true, window, cx);
        });
        cx.run_until_parked();
        (workspace, cx, store)
    }

    #[gpui::test]
    fn should_quit_with_dirty_tab_should_prompt_and_cancel_keeps_window(cx: &mut TestAppContext) {
        let dir = scratch("quit-cancel");
        let (workspace, cx, _) = workspace_with_store(&dir, cx);
        cx.simulate_input("x");
        let now = cx.cx.update(should_quit);
        let asked = cx.has_pending_prompt();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let (unsaved, dirty) = workspace.read_with(cx, |this, cx| {
            (
                this.unsaved,
                this.active_editor()
                    .map(|editor| editor.read(cx).is_dirty()),
            )
        });
        // The held quit is answered no, exactly once.
        let calls = cx.cx.update(|cx| cx.quit_calls());
        assert_eq!(
            (now, asked, unsaved, dirty, cx.windows().len(), calls),
            (
                false,
                true,
                Unsaved::Idle,
                Some(true),
                1,
                QuitCalls { quit: 0, cancel: 1 }
            )
        );
    }

    #[gpui::test]
    fn dont_save_should_depart_and_quit(cx: &mut TestAppContext) {
        let dir = scratch("quit-dont-save");
        let (workspace, cx, store) = workspace_with_store(&dir, cx);
        cx.simulate_input("x");
        let first = cx.cx.update(should_quit);
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();
        let confirmed = workspace.read_with(cx, |this, _| this.unsaved == Unsaved::Departed);
        // The held quit is answered yes, exactly once.
        let calls = cx.cx.update(|cx| cx.quit_calls());
        // A system quit after that is let through without asking.
        let again = cx.cx.update(should_quit);
        let session = store.load().unwrap().unwrap();
        assert_eq!(
            (
                first,
                confirmed,
                calls,
                again,
                session.active_path,
                std::fs::read_to_string(dir.join("notes.txt")).unwrap()
            ),
            (
                false,
                true,
                QuitCalls { quit: 1, cancel: 0 },
                true,
                Some(dir.join("notes.txt")),
                "hello\n".to_owned()
            )
        );
    }

    #[gpui::test]
    fn a_quit_while_a_prompt_is_up_should_not_ask_twice(cx: &mut TestAppContext) {
        let dir = scratch("quit-reentry");
        let (workspace, cx, _) = workspace_with_store(&dir, cx);
        cx.simulate_input("x");
        cx.simulate_keystrokes("cmd-w");
        let now = cx.cx.update(should_quit);
        cx.run_until_parked();
        // The system quit is answered no at once; the close prompt stays the only one.
        let refused = cx.cx.update(|cx| cx.quit_calls());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let open = workspace.read_with(cx, |this, _| this.editors.len());
        let calls = cx.cx.update(|cx| cx.quit_calls());
        assert_eq!(
            (now, refused, cx.has_pending_prompt(), open, calls),
            (
                false,
                QuitCalls { quit: 0, cancel: 1 },
                false,
                1,
                QuitCalls { quit: 0, cancel: 1 }
            )
        );
    }

    #[gpui::test]
    fn cmd_q_while_a_system_quit_is_held_should_leave_it_held(cx: &mut TestAppContext) {
        let dir = scratch("quit-held-cmd-q");
        let (_, cx, _) = workspace_with_store(&dir, cx);
        cx.simulate_input("x");
        let now = cx.cx.update(should_quit);
        cx.run_until_parked();
        cx.dispatch_action(crate::Quit);
        cx.run_until_parked();
        // The logout's prompt is still the one up, and nothing has answered it.
        let held = cx.cx.update(|cx| cx.quit_calls());
        let asked = cx.has_pending_prompt();
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();
        let calls = cx.cx.update(|cx| cx.quit_calls());
        assert_eq!(
            (now, held, asked, calls),
            (
                false,
                QuitCalls::default(),
                true,
                QuitCalls { quit: 1, cancel: 0 }
            )
        );
    }

    #[gpui::test]
    fn closing_dirty_window_should_write_session(cx: &mut TestAppContext) {
        let dir = scratch("close-window");
        let (_, cx, store) = workspace_with_store(&dir, cx);
        cx.simulate_input("x");
        let closed_at_once = cx.simulate_close();
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();
        let session = store.load().unwrap().unwrap();
        assert_eq!(
            (closed_at_once, session.active_path, cx.windows().len()),
            (false, Some(dir.join("notes.txt")), 0)
        );
    }

    #[gpui::test]
    fn close_editor_with_no_tabs_should_close_the_window(cx: &mut TestAppContext) {
        let (_, cx) = workspace(Launch::default(), cx);
        cx.simulate_keystrokes("cmd-w");
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 0);
    }

    #[gpui::test]
    fn a_tab_menu_action_should_close_the_tab_it_was_opened_on(cx: &mut TestAppContext) {
        let dir = scratch("tab-menu-id");
        let file = |name: &str| SavedFile {
            path: dir.join(name),
            line: 1,
            column: 1,
        };
        let (workspace, cx) = workspace(
            Launch {
                files: vec![file("notes.txt"), file("src/main.rs")],
                ..Launch::default()
            },
            cx,
        );
        // The menu was opened on main.rs (index 1); notes.txt closes before it is chosen.
        let open = workspace.update_in(cx, |this, window, cx| {
            let id = this.editors[1].entity_id();
            this.close_editor_at(0, window, cx);
            this.run_menu_action(MenuAction::CloseTab(id), window, cx);
            this.editors.len()
        });
        assert_eq!(open, 0);
    }

    #[gpui::test]
    fn an_untitled_active_tab_should_save_the_nearest_file_as_active(cx: &mut TestAppContext) {
        let dir = scratch("untitled-active");
        let (workspace, cx, _) = workspace_with_store(&dir, cx);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();
        let session = workspace.read_with(cx, Workspace::snapshot);
        assert_eq!(
            (session.active_path, session.active),
            (Some(dir.join("notes.txt")), 0)
        );
    }

    fn notice_texts(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
        workspace.read_with(cx, |this, _| {
            this.notices
                .iter()
                .map(|notice| notice.text.to_string())
                .collect()
        })
    }

    fn one_file(dir: &Path) -> Launch {
        Launch {
            files: vec![SavedFile {
                path: dir.join("notes.txt"),
                line: 1,
                column: 1,
            }],
            ..Launch::default()
        }
    }

    #[gpui::test]
    fn a_config_reload_should_keep_a_save_error_notice(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(Launch::default(), cx);
        workspace.update(cx, |this, cx| {
            this.replace_config_notices(vec!["Invalid config.toml: old".into()], cx);
            this.push_notice("Can't save notes.txt: disk full.", Level::Error, cx);
            this.replace_config_notices(vec!["Invalid config.toml: new".into()], cx);
        });
        assert_eq!(
            notice_texts(&workspace, cx),
            [
                "Can't save notes.txt: disk full.",
                "Invalid config.toml: new"
            ]
        );
    }

    #[gpui::test]
    fn notices_should_be_capped_and_not_repeated(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(Launch::default(), cx);
        workspace.update(cx, |this, cx| {
            for index in 0..7 {
                this.push_notice(format!("problem {index}"), Level::Error, cx);
            }
            this.push_notice("problem 3", Level::Error, cx);
        });
        assert_eq!(
            notice_texts(&workspace, cx),
            [
                "problem 2",
                "problem 4",
                "problem 5",
                "problem 6",
                "problem 3"
            ]
        );
    }

    #[gpui::test]
    fn an_info_notice_should_go_by_itself_and_an_error_stay(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(Launch::default(), cx);
        workspace.update(cx, |this, cx| {
            this.push_notice("hint", Level::Info, cx);
            this.push_notice("failure", Level::Error, cx);
        });
        cx.executor()
            .advance_clock(INFO_NOTICE_LIFETIME + Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(notice_texts(&workspace, cx), ["failure"]);
    }

    #[gpui::test]
    fn a_notice_should_close_on_its_own_cross_and_info_ones_on_escape(cx: &mut TestAppContext) {
        let dir = scratch("notice-dismiss");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        let first = workspace.update(cx, |this, cx| {
            this.push_notice("first", Level::Error, cx);
            this.push_notice("second", Level::Error, cx);
            this.push_notice("hint", Level::Info, cx);
            this.notices[0].id
        });
        cx.run_until_parked();
        assert_eq!(first, 0);
        let cross = cx
            .debug_bounds("dismiss-notice-0")
            .expect("the first notice's ×");
        cx.simulate_click(cross.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let after_click = notice_texts(&workspace, cx);
        let editor_focused = workspace.update_in(cx, |this, window, cx| {
            this.active_editor()
                .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
        });
        // Escape is routine (the find bar, extra cursors): an unread error outlives it.
        cx.simulate_keystrokes("escape");
        assert_eq!(
            (after_click, editor_focused, notice_texts(&workspace, cx)),
            (
                vec!["second".to_owned(), "hint".to_owned()],
                true,
                vec!["second".to_owned()]
            )
        );
    }

    #[gpui::test]
    fn clicks_on_the_window_chrome_should_leave_the_editor_focused(cx: &mut TestAppContext) {
        let dir = scratch("chrome-focus");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        let editor_focused = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, |this, window, cx| {
                this.active_editor()
                    .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
            })
        };
        let before = editor_focused(cx);
        let status = cx.debug_bounds("status-bar").expect("the status bar");
        cx.simulate_click(status.center(), gpui::Modifiers::none());
        let after_status = editor_focused(cx);
        // Past the only tab: the empty end of the tab strip.
        let gap = gpui::point(status.right() - px(20.), px(TOP_BAR / 2.));
        cx.simulate_click(gap, gpui::Modifiers::none());
        assert_eq!(
            (before, after_status, editor_focused(cx)),
            (true, true, true)
        );
    }

    #[gpui::test]
    fn escape_in_the_picker_should_give_the_explorer_its_focus_back(cx: &mut TestAppContext) {
        let dir = scratch("picker-explorer");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                sidebar: true,
                ..one_file(&dir)
            },
            cx,
        );
        cx.simulate_keystrokes("cmd-shift-e cmd-p");
        let opened = workspace.read_with(cx, |this, _| this.picker.is_some());
        cx.simulate_keystrokes("escape");
        let tree_focused = workspace.update_in(cx, |this, window, cx| {
            this.picker.is_none() && this.tree.focus_handle(cx).is_focused(window)
        });
        assert_eq!((opened, tree_focused), (true, true));
    }

    #[gpui::test]
    fn a_menu_opened_over_the_picker_should_keep_its_focus(cx: &mut TestAppContext) {
        let dir = scratch("picker-menu");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        // Blur is only told in an active window.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-p");
        let tab = gpui::point(px(TRAFFIC_LIGHTS + 20.), px(TOP_BAR / 2.));
        cx.simulate_mouse_down(tab, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(tab, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        let menu_focused = workspace.update_in(cx, |this, window, _| {
            this.picker.is_none()
                && this.context_menu.is_some()
                && this.context_menu_focus.is_focused(window)
        });
        cx.simulate_keystrokes("escape");
        let editor_focused = workspace.update_in(cx, |this, window, cx| {
            this.context_menu.is_none()
                && this
                    .active_editor()
                    .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
        });
        assert_eq!((menu_focused, editor_focused), (true, true));
    }

    #[gpui::test]
    fn the_cap_should_drop_info_then_warnings_before_errors(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(Launch::default(), cx);
        workspace.update(cx, |this, cx| {
            this.push_notice("save failed", Level::Error, cx);
            this.push_notice("warning 1", Level::Warning, cx);
            this.push_notice("hint", Level::Info, cx);
            this.push_notice("warning 2", Level::Warning, cx);
            this.push_notice("open failed", Level::Error, cx);
            // Over the cap: the hint goes, then the oldest warning.
            this.push_notice("warning 3", Level::Warning, cx);
            this.push_notice("warning 4", Level::Warning, cx);
        });
        assert_eq!(
            notice_texts(&workspace, cx),
            [
                "save failed",
                "warning 2",
                "open failed",
                "warning 3",
                "warning 4"
            ]
        );
    }

    fn active_state(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> (String, bool) {
        workspace.read_with(cx, |this, cx| {
            this.active_editor()
                .map_or_else(Default::default, |editor| {
                    let editor = editor.read(cx);
                    (editor.title().to_string(), editor.is_dirty())
                })
        })
    }

    #[gpui::test]
    fn a_file_deleted_on_disk_should_leave_its_tab_unsaved_and_say_so(cx: &mut TestAppContext) {
        let dir = scratch("deleted");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        std::fs::remove_file(dir.join("notes.txt")).unwrap();
        workspace.update_in(cx, Workspace::on_activated);
        cx.run_until_parked();
        // Told once, not at every return to the window.
        workspace.update_in(cx, Workspace::on_activated);
        cx.run_until_parked();
        let state = active_state(&workspace, cx);
        let notices = notice_texts(&workspace, cx);
        cx.simulate_keystrokes("cmd-w");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let open = workspace.read_with(cx, |this, _| this.editors.len());
        assert_eq!(
            (state, notices, open),
            (
                ("notes.txt (deleted)".to_owned(), true),
                vec![
                    "notes.txt was deleted on disk. Its contents are still here; save to write it again."
                        .to_owned()
                ],
                1
            )
        );
    }

    #[gpui::test]
    fn a_symlink_changed_after_opening_should_refuse_the_first_save(cx: &mut TestAppContext) {
        let dir = scratch("symlink");
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(dir.join("a.txt"), &link).unwrap();
        let (workspace, cx) = workspace(
            Launch {
                files: vec![SavedFile {
                    path: link.clone(),
                    line: 1,
                    column: 1,
                }],
                ..Launch::default()
            },
            cx,
        );
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(dir.join("b.txt"), &link).unwrap();
        cx.simulate_input("x");
        cx.simulate_keystrokes("cmd-s");
        cx.run_until_parked();
        // The link now leads to a file that differs from the one read: asked first.
        if cx.has_pending_prompt() {
            cx.simulate_prompt_answer("Overwrite");
            cx.run_until_parked();
        }
        let (_, dirty) = active_state(&workspace, cx);
        let refused = notice_texts(&workspace, cx)
            .iter()
            .any(|notice| notice.starts_with("Can't save"));
        assert_eq!(
            (
                std::fs::read_to_string(dir.join("a.txt")).unwrap(),
                std::fs::read_to_string(dir.join("b.txt")).unwrap(),
                dirty,
                refused
            ),
            ("a\n".to_owned(), "b\n".to_owned(), true, true)
        );
    }

    #[gpui::test]
    fn opening_should_tell_of_mixed_line_endings_and_long_lines(cx: &mut TestAppContext) {
        let dir = scratch("open-notices");
        std::fs::write(dir.join("mixed.txt"), "a\r\nb\n").unwrap();
        let long = format!("fn main() {{}} // {}\n", "x".repeat(LONG_LINE));
        std::fs::write(dir.join("long.rs"), long).unwrap();
        let (workspace, cx) = workspace(Launch::default(), cx);
        workspace.update_in(cx, |this, window, cx| {
            this.open_path(&dir.join("mixed.txt"), true, window, cx);
            this.open_path(&dir.join("long.rs"), true, window, cx);
            // Already open: nothing is told again.
            this.open_path(&dir.join("mixed.txt"), true, window, cx);
        });
        let notices = notice_texts(&workspace, cx);
        let levels = workspace.read_with(cx, |this, _| {
            this.notices
                .iter()
                .map(|notice| notice.level)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            (notices.len(), levels),
            (2, vec![Level::Warning, Level::Info])
        );
        assert!(notices[0].starts_with("mixed.txt had mixed line endings"));
        assert_eq!(
            notices[1],
            "Syntax highlighting is off: long.rs has a line over 20,000 characters."
        );
    }

    #[gpui::test]
    fn save_as_should_suggest_the_file_name_without_deleted(cx: &mut TestAppContext) {
        let dir = scratch("save-as-name");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        std::fs::remove_file(dir.join("notes.txt")).unwrap();
        workspace.update_in(cx, Workspace::on_activated);
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-n");
        let names = workspace.read_with(cx, |this, cx| {
            this.editors
                .iter()
                .map(|editor| {
                    let editor = editor.read(cx);
                    (editor.title().to_string(), save_as_name(editor).to_string())
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            names,
            [
                ("notes.txt (deleted)".to_owned(), "notes.txt".to_owned()),
                ("Untitled-1".to_owned(), "Untitled-1".to_owned())
            ]
        );
    }

    #[gpui::test]
    fn escape_in_the_picker_should_not_focus_a_hidden_explorer(cx: &mut TestAppContext) {
        let dir = scratch("picker-hidden-explorer");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                sidebar: true,
                ..one_file(&dir)
            },
            cx,
        );
        cx.simulate_keystrokes("cmd-shift-e cmd-p");
        workspace.update_in(cx, Workspace::toggle_sidebar);
        cx.simulate_keystrokes("escape");
        let editor_focused = workspace.update_in(cx, |this, window, cx| {
            this.picker.is_none()
                && !this.sidebar
                && this
                    .active_editor()
                    .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
        });
        assert!(editor_focused);
    }

    #[gpui::test]
    fn go_to_line_with_no_file_open_should_say_so_and_not_open(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(Launch::default(), cx);
        workspace.update_in(cx, |this, window, cx| this.open_picker(":", window, cx));
        let opened = workspace.read_with(cx, |this, _| this.picker.is_some());
        assert_eq!(
            (opened, notice_texts(&workspace, cx)),
            (false, vec!["Open a file to go to a line.".to_owned()])
        );
    }

    fn right_click_tab(
        cx: &mut VisualTestContext,
        modifiers: gpui::Modifiers,
        button: MouseButton,
    ) {
        let tab = gpui::point(px(TRAFFIC_LIGHTS + 20.), px(TOP_BAR / 2.));
        cx.simulate_mouse_down(tab, button, modifiers);
        cx.simulate_mouse_up(tab, button, modifiers);
        cx.run_until_parked();
    }

    fn highlighted(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<usize> {
        workspace.read_with(cx, |this, _| {
            this.context_menu.as_ref().and_then(|menu| menu.highlighted)
        })
    }

    #[gpui::test]
    fn the_context_menu_should_move_with_the_arrows_and_run_on_enter(cx: &mut TestAppContext) {
        let dir = scratch("menu-keys");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        right_click_tab(cx, gpui::Modifiers::none(), MouseButton::Right);
        // Close(0), Close Others(1, off), Close to the Right(2, off), Close Saved(3),
        // Close All(4), separator(5), Copy Path(6), Copy Relative Path(7, off: no folder),
        // Reveal in Finder(8).
        let mut seen = vec![highlighted(&workspace, cx)];
        for key in ["down", "down", "up", "up", "down", "down", "down", "down"] {
            cx.simulate_keystrokes(key);
            seen.push(highlighted(&workspace, cx));
        }
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let closed = workspace.read_with(cx, |this, _| this.context_menu.is_none());
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            (seen, closed, copied),
            (
                vec![
                    None,
                    Some(0),
                    Some(3),
                    Some(0),
                    Some(8),
                    Some(0),
                    Some(3),
                    Some(4),
                    Some(6)
                ],
                true,
                Some(dir.join("notes.txt").display().to_string())
            )
        );
    }

    #[gpui::test]
    fn the_pointer_should_move_the_menu_highlight(cx: &mut TestAppContext) {
        let dir = scratch("menu-hover");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        right_click_tab(cx, gpui::Modifiers::none(), MouseButton::Right);
        cx.simulate_keystrokes("down");
        let row = cx.debug_bounds("context-menu-item-4").unwrap();
        cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::none());
        cx.run_until_parked();
        let hovered = highlighted(&workspace, cx);
        cx.simulate_keystrokes("down");
        assert_eq!((hovered, highlighted(&workspace, cx)), (Some(4), Some(6)));
    }

    #[gpui::test]
    fn a_control_click_let_go_of_control_first_should_not_switch_tabs(cx: &mut TestAppContext) {
        let dir = scratch("tab-ctrl-release");
        let (workspace, cx) = workspace(two_files(&dir), cx);
        workspace.update_in(cx, |this, window, cx| this.activate(1, window, cx));
        let tab = gpui::point(px(TRAFFIC_LIGHTS + 20.), px(TOP_BAR / 2.));
        cx.simulate_mouse_down(tab, MouseButton::Left, gpui::Modifiers::control());
        cx.simulate_mouse_up(tab, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        let (active, open) =
            workspace.read_with(cx, |this, _| (this.active, this.context_menu.is_some()));
        assert_eq!((active, open), (Some(1), true));
    }

    #[gpui::test]
    fn the_pointer_leaving_the_menu_should_take_the_highlight(cx: &mut TestAppContext) {
        let dir = scratch("menu-leave");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        right_click_tab(cx, gpui::Modifiers::none(), MouseButton::Right);
        let row = cx.debug_bounds("context-menu-item-4").unwrap();
        cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::none());
        cx.run_until_parked();
        let hovered = highlighted(&workspace, cx);
        let menu = cx.debug_bounds("context-menu").unwrap();
        let outside = gpui::point(menu.right() + px(40.), menu.bottom() + px(40.));
        cx.simulate_mouse_move(outside, None, gpui::Modifiers::none());
        cx.run_until_parked();
        let left = highlighted(&workspace, cx);
        // Enter with nothing highlighted closes the menu, closing no tab.
        cx.simulate_keystrokes("enter");
        let tabs = workspace.read_with(cx, |this, _| this.editors.len());
        assert_eq!((hovered, left, tabs), (Some(4), None, 1));
    }

    #[gpui::test]
    fn a_control_click_on_a_tab_should_open_its_menu(cx: &mut TestAppContext) {
        let dir = scratch("tab-ctrl-click");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        right_click_tab(cx, gpui::Modifiers::control(), MouseButton::Left);
        let open = workspace.update_in(cx, |this, window, _| {
            this.context_menu.is_some() && this.context_menu_focus.is_focused(window)
        });
        assert!(open);
    }

    #[gpui::test]
    fn a_rename_in_the_explorer_should_survive_the_window_coming_back(cx: &mut TestAppContext) {
        let dir = scratch("rename-activation");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                ..Launch::default()
            },
            cx,
        );
        let tree = workspace.read_with(cx, |this, _| this.tree.clone());
        tree.update_in(cx, |tree, window, cx| {
            tree.begin_rename_at(&dir.join("notes.txt"), window, cx);
        });
        workspace.update_in(cx, Workspace::on_activated);
        cx.run_until_parked();
        assert!(tree.read_with(cx, |tree, _| tree.is_naming()));
    }

    #[gpui::test]
    fn a_file_reached_another_way_should_open_in_its_tab(cx: &mut TestAppContext) {
        let dir = scratch("same-file");
        std::os::unix::fs::symlink(dir.join("notes.txt"), dir.join("link.txt")).unwrap();
        let (workspace, cx) = workspace(one_file(&dir), cx);
        workspace.update_in(cx, |this, window, cx| {
            this.open_path(&dir.join("link.txt"), true, window, cx);
            this.open_path(&dir.join("src/../notes.txt"), true, window, cx);
        });
        let tabs = workspace.read_with(cx, |this, _| this.editors.len());
        assert_eq!(tabs, 1);
    }

    fn two_files(dir: &Path) -> Launch {
        std::fs::write(dir.join("other.txt"), "other\n").unwrap();
        Launch {
            files: ["notes.txt", "other.txt"]
                .map(|name| SavedFile {
                    path: dir.join(name),
                    line: 1,
                    column: 1,
                })
                .into(),
            ..Launch::default()
        }
    }

    /// Save As of the tab in front onto `onto`; `answer` for the prompt, if one comes.
    fn save_as_onto(
        workspace: &Entity<Workspace>,
        onto: PathBuf,
        answer: Option<&str>,
        cx: &mut VisualTestContext,
    ) -> (bool, Vec<Option<PathBuf>>) {
        workspace.update_in(cx, |this, window, cx| {
            let last = this.editors.len() - 1;
            this.activate(last, window, cx);
        });
        cx.simulate_input("mine ");
        workspace.update_in(cx, |this, window, cx| this.save_active(true, window, cx));
        cx.run_until_parked();
        cx.simulate_new_path_selection(move |_| Some(onto));
        cx.run_until_parked();
        let asked = cx.has_pending_prompt();
        if let Some(answer) = answer {
            cx.simulate_prompt_answer(answer);
            cx.run_until_parked();
        }
        let paths = workspace.read_with(cx, |this, cx| {
            this.editors
                .iter()
                .map(|editor| editor.read(cx).path().map(Path::to_owned))
                .collect()
        });
        (asked, paths)
    }

    #[gpui::test]
    fn save_as_onto_a_clean_open_file_should_take_its_tab(cx: &mut TestAppContext) {
        let dir = scratch("save-as-clean");
        let (workspace, cx) = workspace(two_files(&dir), cx);
        let (asked, paths) = save_as_onto(&workspace, dir.join("notes.txt"), None, cx);
        let written = std::fs::read_to_string(dir.join("notes.txt")).unwrap();
        assert_eq!(
            (asked, paths, written.as_str()),
            (false, vec![Some(dir.join("notes.txt"))], "mine other\n")
        );
    }

    #[gpui::test]
    fn a_failed_save_as_onto_an_unsaved_open_file_should_keep_its_tab(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("save-as-fails");
        let (workspace, cx) = workspace(two_files(&dir), cx);
        workspace.update_in(cx, |this, window, cx| this.activate(0, window, cx));
        cx.simulate_input("theirs ");
        // Nothing can be written there now.
        let lock = |mode| {
            for path in [dir.join("notes.txt"), dir.clone()] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        lock(0o555);
        let (asked, paths) = save_as_onto(&workspace, dir.join("notes.txt"), Some("Replace"), cx);
        lock(0o755);
        let theirs = workspace.read_with(cx, |this, cx| {
            let editor = this.editors[0].read(cx);
            (editor.document().rope().to_string(), editor.is_dirty())
        });
        assert_eq!(
            (asked, paths, theirs),
            (
                true,
                vec![Some(dir.join("notes.txt")), Some(dir.join("other.txt"))],
                ("theirs hello\n".to_owned(), true)
            )
        );
    }

    #[gpui::test]
    fn reopening_the_last_session_should_leave_nothing_to_go_back_to(cx: &mut TestAppContext) {
        let dir = scratch("restore-back");
        let (workspace, cx) = workspace(two_files(&dir), cx);
        let back = cx.update(|window, cx| window.is_action_available(&GoBack, cx));
        drop(workspace);
        assert!(!back);
    }

    #[gpui::test]
    fn restart_language_server_with_none_for_the_file_should_say_so(cx: &mut TestAppContext) {
        let dir = scratch("restart-none");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        cx.dispatch_action(RestartLanguageServer);
        assert_eq!(
            notice_texts(&workspace, cx),
            ["No language server is running for notes.txt."]
        );
    }

    #[gpui::test]
    fn save_as_onto_an_unsaved_open_file_should_ask_and_keep_both_on_cancel(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("save-as-dirty");
        let (workspace, cx) = workspace(two_files(&dir), cx);
        workspace.update_in(cx, |this, window, cx| this.activate(0, window, cx));
        cx.simulate_input("theirs ");
        let (asked, paths) = save_as_onto(&workspace, dir.join("notes.txt"), Some("Cancel"), cx);
        let written = std::fs::read_to_string(dir.join("notes.txt")).unwrap();
        assert_eq!(
            (asked, paths, written.as_str()),
            (
                true,
                vec![Some(dir.join("notes.txt")), Some(dir.join("other.txt"))],
                "hello\n"
            )
        );
    }

    #[gpui::test]
    fn activating_a_tab_off_the_strip_should_scroll_it_into_view(cx: &mut TestAppContext) {
        let dir = scratch("tab-scroll");
        let files = (0..40)
            .map(|index| {
                let path = dir.join(format!("file-{index}.txt"));
                std::fs::write(&path, "").unwrap();
                SavedFile {
                    path,
                    line: 1,
                    column: 1,
                }
            })
            .collect();
        let (workspace, cx) = workspace(
            Launch {
                files,
                ..Launch::default()
            },
            cx,
        );
        let offset = |workspace: &Entity<Workspace>, index, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |this, window, cx| this.activate(index, window, cx));
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            workspace.read_with(cx, |this, _| this.tab_scroll.offset().x)
        };
        let last = offset(&workspace, 39, cx);
        let first = offset(&workspace, 0, cx);
        assert!(last < px(0.), "the last tab scrolled into view: {last:?}");
        assert_eq!(first, px(0.));
    }

    #[gpui::test]
    fn reveal_in_finder_of_a_deleted_file_should_say_so(cx: &mut TestAppContext) {
        let dir = scratch("reveal-gone");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        std::fs::remove_file(dir.join("notes.txt")).unwrap();
        workspace.update(cx, Workspace::reveal_in_finder);
        assert_eq!(
            notice_texts(&workspace, cx),
            vec!["Can't reveal notes.txt in Finder: it no longer exists.".to_owned()]
        );
    }

    #[gpui::test]
    fn an_app_error_should_show_in_the_window(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(Launch::default(), cx);
        cx.update(|_, cx| show_error("Can't open keymap.toml: denied.".to_owned(), cx));
        cx.run_until_parked();
        assert_eq!(
            notice_texts(&workspace, cx),
            vec!["Can't open keymap.toml: denied.".to_owned()]
        );
    }

    #[gpui::test]
    fn commands_with_nothing_to_act_on_should_be_unavailable(cx: &mut TestAppContext) {
        let dir = scratch("no-target");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        let available = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                [
                    window.is_action_available(&RevealInFinder, cx),
                    window.is_action_available(&CopyPath, cx),
                    window.is_action_available(&RevertFile, cx),
                    window.is_action_available(&GoForward, cx),
                    window.is_action_available(&NextEditor, cx),
                    window.is_action_available(&RestartLanguageServer, cx),
                ]
            })
        };
        let file = available(cx);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();
        let untitled = available(cx);
        drop(workspace);
        assert_eq!(
            (file, untitled),
            (
                [true, true, false, false, false, true],
                [false, false, false, false, true, true]
            )
        );
    }

    #[test]
    fn thousands_should_be_grouped() {
        assert_eq!(
            [1, 999, 1_000, 20_000, 1_234_567].map(group_thousands),
            ["1", "999", "1,000", "20,000", "1,234,567"]
        );
    }

    #[gpui::test]
    fn an_edit_made_while_the_disk_is_read_should_be_kept(cx: &mut TestAppContext) {
        let dir = scratch("edit-during-read");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(dir.join("notes.txt"), "changed elsewhere\n").unwrap();
        // The check starts on a clean editor (so it reads the file to reload it), and the
        // user types before it comes back.
        workspace.update_in(cx, Workspace::on_activated);
        cx.simulate_input("x");
        cx.run_until_parked();
        let (text, dirty, conflict) = workspace.read_with(cx, |this, cx| {
            let editor = this.active_editor().unwrap().read(cx);
            (
                editor.document().rope().to_string(),
                editor.is_dirty(),
                editor.conflict,
            )
        });
        assert_eq!(
            (text.as_str(), dirty, conflict, notice_texts(&workspace, cx)),
            (
                "xhello\n",
                true,
                true,
                vec![
                    "notes.txt changed on disk. Your unsaved edits are kept; saving asks before replacing the file."
                        .to_owned()
                ]
            )
        );
    }

    #[gpui::test]
    fn a_rescan_asked_for_during_a_walk_should_wait_for_it(cx: &mut TestAppContext) {
        let dir = scratch("one-walk");
        let (workspace, cx) = workspace(
            Launch {
                folder: Some(dir.clone()),
                ..Launch::default()
            },
            cx,
        );
        cx.run_until_parked();
        let before = workspace.read_with(cx, |this, _| this.walks);
        workspace.update(cx, |this, cx| {
            this.refresh_files(cx);
            this.refresh_files(cx);
            this.refresh_files(cx);
        });
        let during = workspace.read_with(cx, |this, _| this.walks - before);
        std::fs::write(dir.join("later.txt"), "").unwrap();
        cx.run_until_parked();
        let (after, found) = workspace.read_with(cx, |this, _| {
            (
                this.walks - before,
                this.project_files.contains(&PathBuf::from("later.txt")),
            )
        });
        // One walk at once; the two asked for meanwhile make one more, not two.
        assert_eq!((during, after, found), (1, 2, true));
    }

    #[gpui::test]
    fn back_should_follow_an_edit_made_above_where_it_returns(cx: &mut TestAppContext) {
        let dir = scratch("back-anchor");
        std::fs::write(dir.join("notes.txt"), "a\nb\nc\nd\n").unwrap();
        let (workspace, cx) = workspace(one_file(&dir), cx);
        let editor = workspace.read_with(cx, |this, _| this.active_editor().unwrap().clone());
        editor.update(cx, |editor, cx| editor.select_and_center(6..6, cx));
        workspace.update(cx, |this, cx| {
            let here = this.location(cx).unwrap();
            this.back.push(here);
        });
        editor.update(cx, |editor, cx| editor.select_and_center(0..0, cx));
        cx.simulate_input("new\n");
        workspace.update_in(cx, |this, window, cx| this.navigate(true, window, cx));
        let head = editor.read_with(cx, |editor, _| {
            editor.document().selections().primary().head
        });
        // "d" moved from 6 to 10 with the four characters typed above it.
        assert_eq!(head, 10);
    }

    #[gpui::test]
    fn a_hard_link_should_open_in_a_tab_of_its_own(cx: &mut TestAppContext) {
        let dir = scratch("hard-link");
        std::fs::hard_link(dir.join("notes.txt"), dir.join("hard.txt")).unwrap();
        let (workspace, cx) = workspace(one_file(&dir), cx);
        workspace.update_in(cx, |this, window, cx| {
            this.open_path(&dir.join("hard.txt"), true, window, cx);
            this.open_path(&dir.join("src/../notes.txt"), true, window, cx);
        });
        let tabs = workspace.read_with(cx, |this, _| this.editors.len());
        assert_eq!(tabs, 2);
    }

    #[gpui::test]
    fn back_after_save_as_should_return_to_the_saved_tab(cx: &mut TestAppContext) {
        let dir = scratch("back-save-as");
        std::fs::write(dir.join("notes.txt"), "a\nb\nc\nd\n").unwrap();
        let (workspace, cx) = workspace(one_file(&dir), cx);
        let editor = workspace.read_with(cx, |this, _| this.active_editor().unwrap().clone());
        editor.update(cx, |editor, cx| editor.select_and_center(6..6, cx));
        workspace.update(cx, |this, cx| {
            let here = this.location(cx).unwrap();
            this.push_back(here, cx);
        });
        editor.update(cx, |editor, cx| editor.select_and_center(0..0, cx));
        let (_, paths) = save_as_onto(&workspace, dir.join("b.txt"), None, cx);
        workspace.update_in(cx, |this, window, cx| this.navigate(true, window, cx));
        let (tabs, head) = workspace.read_with(cx, |this, cx| {
            let active = this.active_editor().unwrap().read(cx);
            (
                this.editors
                    .iter()
                    .map(|editor| editor.read(cx).path().map(Path::to_owned))
                    .collect::<Vec<_>>(),
                (
                    active.path().map(Path::to_owned),
                    active.document().selections().primary().head,
                ),
            )
        });
        // "d" moved from 6 to 11 with "mine " typed above it before the save.
        assert_eq!(paths, vec![Some(dir.join("b.txt"))]);
        assert_eq!(
            (tabs, head),
            (vec![Some(dir.join("b.txt"))], (Some(dir.join("b.txt")), 11))
        );
    }

    #[gpui::test]
    fn back_should_follow_save_as_after_the_tab_closes(cx: &mut TestAppContext) {
        let dir = scratch("back-save-as-closed");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        workspace.update(cx, |this, cx| {
            let here = this.location(cx).unwrap();
            this.push_back(here, cx);
        });
        save_as_onto(&workspace, dir.join("b.txt"), None, cx);
        workspace.update_in(cx, |this, window, cx| {
            this.remove_editor(0, window, cx);
            this.navigate(true, window, cx);
        });
        let open = workspace.read_with(cx, |this, cx| {
            this.editors
                .iter()
                .map(|editor| editor.read(cx).path().map(Path::to_owned))
                .collect::<Vec<_>>()
        });
        assert_eq!(open, vec![Some(dir.join("b.txt"))]);
    }

    #[gpui::test]
    fn back_should_keep_at_most_its_limit_and_release_the_rest(cx: &mut TestAppContext) {
        let dir = scratch("back-limit");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        let editor = workspace.read_with(cx, |this, _| this.active_editor().unwrap().clone());
        let (len, first) = workspace.update(cx, |this, cx| {
            let first = this.location(cx).unwrap();
            let anchor = first.anchor.unwrap().1;
            this.push_back(first, cx);
            for _ in 0..BACK_LIMIT + 20 {
                let here = this.location(cx).unwrap();
                this.push_back(here, cx);
            }
            (this.back.len(), anchor)
        });
        let held = editor.read_with(cx, |editor, _| editor.resolve(first));
        assert_eq!((len, held), (BACK_LIMIT, None));
    }

    #[gpui::test]
    fn a_change_found_while_composing_should_reload_once_the_composition_ends(
        cx: &mut TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;
        let dir = scratch("check-composing");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        let editor = workspace.read_with(cx, |this, _| this.active_editor().unwrap().clone());
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "zh", None, window, cx);
        });
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(dir.join("notes.txt"), "changed elsewhere\n").unwrap();
        workspace.update_in(cx, Workspace::on_activated);
        cx.run_until_parked();
        let text = |cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.document().rope().to_string())
        };
        let during = text(cx);
        // The IME cancels the composition.
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "", None, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            (during.as_str(), text(cx).as_str()),
            ("zhhello\n", "changed elsewhere\n")
        );
    }

    #[gpui::test]
    fn a_disk_check_asked_for_during_another_should_wait_for_it(cx: &mut TestAppContext) {
        let dir = scratch("one-disk-check");
        let (workspace, cx) = workspace(one_file(&dir), cx);
        cx.run_until_parked();
        let before = workspace.read_with(cx, |this, _| this.disk_checks);
        workspace.update(cx, |this, cx| {
            this.check_disk(cx);
            this.check_disk(cx);
            this.check_disk(cx);
        });
        cx.run_until_parked();
        let after = workspace.read_with(cx, |this, _| this.disk_checks - before);
        // The first isn't cancelled; the two asked for meanwhile make one more.
        assert_eq!(after, 2);
    }

    #[gpui::test]
    fn a_tab_closed_during_a_disk_check_should_be_left_alone(cx: &mut TestAppContext) {
        let dir = scratch("check-closed");
        let (workspace, cx) = workspace(two_files(&dir), cx);
        let editor = workspace.read_with(cx, |this, _| this.editors[0].clone());
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(dir.join("notes.txt"), "changed elsewhere\n").unwrap();
        workspace.update_in(cx, |this, window, cx| {
            this.check_disk(cx);
            this.remove_editor(0, window, cx);
        });
        cx.run_until_parked();
        let text = editor.read_with(cx, |editor, _| editor.document().rope().to_string());
        assert_eq!(text, "hello\n");
    }
}
