# Changelog

Notable changes to Kiled. The download is always the latest build
([`Kiled-arm64.dmg`](https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/Kiled-arm64.dmg)); the
versions below are how we track releases, and match `Cargo.toml` and the app's Info.plist.

## Unreleased

## 0.0.15 — 2026-12-03

- **Quitting from the Dock or logging out asks about unsaved files**, as ⌘Q does: Cancel
  keeps Kiled open. Closing a window with changes saves the session and stops its servers.
- **A Window menu** with Minimize (⌘M) and Zoom, and ⌘W with no tabs left closes the window,
  as in VS Code.
- **Language servers are found on your `PATH` first.** A project's own `node_modules/.bin`
  is only a fallback, and only for a file inside the folder you opened, so opening a lone
  file never runs a program from the folder it is in. `[servers]` commands still win.
  Reopening a folder reuses its server, and diagnostics show for paths like `a+b` or
  `@scope`.
- **Restart Language Server** (Command Palette) restarts the server for the file in front.
  A server that crashed or wasn't found is tried again when you come back to Kiled, at most
  every 30 s, while its files are open.
- **A file deleted on disk** keeps its tab, titled "(deleted)" and counted as unsaved, so
  closing it asks and saving writes it back. You are told once.
- **Safer saves.** A symlink pointed elsewhere since the file was opened is refused rather
  than written through; a symlink deleted meanwhile is made again; a lost ACL is reported;
  a change of permissions or attributes alone is no longer a conflict, and a change on disk
  of the same size is caught. Save As suggests the file's own name and writes first, so a
  failed one leaves the tab as it was; saving onto a file open in another tab replaces that
  tab, asking first if it has changes. A file reached through a symlink, `..` or other
  letter case opens in the tab it already has; hard links open in tabs of their own.
- **The session** reopens the right tab in front, names files it couldn't reopen because
  they were moved or deleted, and keeps a session file it can't read as
  `session.toml.bak` instead of losing it.
- **Mixed line endings** are noticed on open: a notice says what they will be saved as.
  Edits from a formatter, completion or replace no longer add blank lines to CRLF files.
- **Minified files no longer freeze the editor.** Syntax highlighting turns off while any
  line is over 20,000 characters, and a notice says so; a 6.4 MB one-line JSON opens in 5 ms
  and scrolls without stalling.
- **Notices sit bottom right**, above the status bar, out of the find bar's way: at most
  five, no repeats, each with its own close button. Information ones go after 8 s and
  Escape clears them; warnings and errors stay until closed.
- **An unknown key in `config.toml`** is named in a notice and skipped; the rest of the file
  still applies. Settings edits keep the file's comments and line endings.
- **Find and replace** follow VS Code: regex templates read `$1px` as group 1 then "px",
  and take `$&`, `\n` and `\t`; `^` and `$` match at every line; Replace works by mouse;
  Replace All has no cap; ⌘F starts from the word at the cursor; Tab moves between Find and
  Replace.
- **Tab on part of one line** replaces it with an indent, as VS Code does; across lines it
  still indents them.
- **Undo goes a word at a time** while typing, and keeps at most 10,000 steps or 64 MB.
- **Auto-closed pairs** follow VS Code's rule: a closer is typed over, and Backspace removes
  the empty pair, only when Kiled inserted it and the cursor is still inside; a closer that
  was already in the file stays.
- **Multiple cursors:** a line copied at one cursor and pasted at several goes to each again;
  ⌥⌘↑/↓ adds a cursor beside every cursor; ⌘↩, ⇧⌘↩ and whole-line paste act once per line;
  Delete Line keeps each cursor's column; ⌘D searches on from the newest selection.
- **⌃A goes to column 1**, as in every macOS text field.
- **Completion:** a reply that arrives after you've left the word is dropped, and one in the
  same word narrows to what you typed since; the menu lists at most 200 items; requests give
  up after 10 s (30 s for formatting); snippets insert as plain text with their placeholders
  removed.
- **Recording a shortcut** no longer swallows keys typed in other windows. Escape cancels
  it, Tab moves on, and a key without ⌘, ⌃, ⌥ or fn that types a character (a letter, Space)
  is refused.
- **Settings works from the keyboard**: Tab and ⇧Tab move through every control with a focus
  ring, and Space or Enter presses it. Text fields undo and redo by word, select a word on
  double-click, and take the Edit menu's Undo, Redo, Cut, Copy, Paste and Select All.
- **Right-click menus work from the keyboard**: ↑↓ move, Enter runs. ⌃-click opens them on
  tabs and in the explorer.
- **Drags select past the editor's edge**, scrolling as they go.
- **Go to File** ranks large folders in the background, so typing stays smooth.
- **Back and Forward** land on the same code after edits above it, follow a file through
  Save As, and remember the last 100 places.
- **Coming back to Kiled** checks open files and the explorer for changes in the background,
  so it doesn't stall on a slow disk. A file changed while you were composing with an input
  method is looked at again once the composition ends.
- **Updates are checked again before they install**, and a failed check offers
  **Try Again**. Downloads are HTTPS only, from this repository only.
- **Muted text and comments** are easier to read: they meet WCAG AA contrast in every theme.
- The app now carries its third-party license notices
  (`Kiled.app/Contents/Resources/THIRD-PARTY-LICENSES.html`).

## 0.0.14 — 2026-11-30

- **A new icon**, in the grain construction of Kil's and Tap's: three code lines and the I-beam
  cursor as lit squares on a night plate, in mint.

## 0.0.13 — 2026-11-18

- Path completion in Go to File now matches fuzzily, not by prefix: `kli` lists `.killi`
  and `nt` lists `notes.txt`, best matches first.

## 0.0.12 — 2026-11-18

- A typed path in Go to File (⌘P, or after ⇧⌘P's `>`) now completes step by step: typing
  `~/.ki` lists `.killi`, and confirming a folder fills it in (`~/.killi/`) and lists what
  is in it, instead of waiting for the whole path of a file.
## 0.0.11 — 2026-11-18

- Go to File (⌘P) now lights the folder path too: each result shows its folder as a path
  (`src/`, `~/code/`) with the matched chars highlighted in it as you type, so a query
  matching the folder shows where it matched, and the best match's path stays in full.

## 0.0.10 — 2026-11-11

- **Clearer interface copy.** Buttons, empty states, settings and shortcut recording use
  specific labels. Save, file, configuration, language-server, session and update failures
  explain what happened and how to recover.

## 0.0.9 — 2026-11-09

- **Right-click menus.** A tab offers closing (this tab, others, to the right, saved,
  all), Copy Path and Reveal in Finder; an explorer file opens, copies its path and reveals
  in Finder, a folder also creates entries inside and expands or collapses, and both rename
  and move to the Trash; the editor offers Cut, Copy, Paste and Select All. A click elsewhere
  or Escape closes the menu.

## 0.0.8 — 2026-11-09

- **Editing acts like VS Code in more corners.** Tab with a selection indents the
  lines instead of replacing the text; a cursor before a closer steps over it even
  when other cursors insert; the status bar counts a tab as one column, so Go to
  Line and reopened sessions land where shown; clicks below the last line land on
  it; shift-click extends from the newest cursor.
- Trigger Suggest and Format Document say there is no language server for the file
  instead of staying silent.
- **Updates download again.** GitHub's `github.com/<repo>/raw/<branch>/<file>` link answers
  **504**, so the updater could not download a release (**Kiled can't update right now**),
  and the README's download link was dead too. Every file Kiled fetches now comes from
  `raw.githubusercontent.com`, which serves the same bytes, and a failure no longer says
  `curl: curl:`. Because the broken link is in the updater itself, this release has to be
  installed by hand once; later ones arrive on their own again.

## 0.0.7 — 2026-11-08

- **Drop files on the window to open them.** Files open as tabs and a folder becomes the
  workspace's folder, as Finder's Open With does; unsaved changes are asked about first.
- **Keyboard shortcuts can be changed again.** Recording a new shortcut in
  **Settings ▸ Keyboard** swallowed the keypress and saved nothing, and
  **Keyboard Shortcuts…** (⌘K ⌘S) wrote `keymap.toml` without ever opening it. Both work
  now, and pressing fn on its own is no longer taken as a shortcut.

## 0.0.6 — 2026-11-08

- **The explorer manages files now.** New File and New Folder (named in place in the tree;
  a new file opens at once), **F2** renames, and **⌘⌫** moves to the Trash after asking —
  a file with unsaved changes is refused until it is saved or closed. Renaming a file or
  folder takes its open editors with it. The sidebar also has Collapse and Refresh, and
  Home/End jump to the first and last rows.
- **Reveal in Finder**, **Copy Path** and **Copy Relative Path** for the file in front (File
  menu, Command Palette).
- **Close Other Editors**, **Close Editors to the Right** and **Close Saved Editors** (⌘K U),
  asking about unsaved changes as closing one does.
- **A new icon**, Kil's sibling redrawn on killi's: the same iced square, stick and spark,
  with code lines and a text cursor where killi has its `>_`.

## 0.0.5 — 2026-10-25

- **Tabs sit on solid backgrounds of their own** instead of the tab bar showing through:
  the active tab is the editor's surface and runs into the editor, inactive tabs are
  distinct and brighten under the pointer. An unsaved file's dot gives way to × under the
  pointer, which is also when an inactive tab shows its ×, and long file names truncate.

## 0.0.4 — 2026-10-24

- **Kiled updates itself.** It checks at launch and every six hours, downloads a new release in
  the background, checks its checksum, Developer ID signature and notarization, and installs
  it when Kiled quits. **Kiled ▸ Check for Updates…** (in the Command Palette too) checks now
  and offers **Restart Now**, which asks about unsaved files as Quit does. Turn it off with
  **Settings ▸ Updates** or `auto_update = false`. This release has to be installed by hand
  once; later ones arrive on their own.

## 0.0.3 — 2026-10-24

- **Go to File** lists the files you opened lately first, so ⌘P and Enter go back to the
  previous file. While a big folder is still being listed it says so, instead of asking you
  to open a folder, and fills in when done. ⌘P pressed again steps down the list.
- **Revert File** (File menu, Command Palette) puts the file back as it is on disk, as one
  undoable step. Saving a file someone else changed offers **Reload from Disk** beside
  Overwrite.
- A language server that isn't installed is noted quietly in the status bar, with how to
  install it, not in the color of a failure.
- Two tabs with the same file name show their folders. Escape in the explorer goes back to
  the editor. The window's close button shows the edited dot while a tab is unsaved.

## 0.0.2 — 2026-10-24

- **Tabs** show their file's full path when the pointer rests on them.
- **Go to File** and the **Command Palette** open any file on the Mac by its path: type
  `~/.npmrc` or `/etc/hosts`, with or without a folder open.

## 0.0.1 — 2026-10-21

The first version: a code editor and nothing else.

- **VS Code's keys** by default, all rebindable in **Settings ▸ Keyboard** or
  `~/.config/kiled/keymap.toml`, as in Kil; the menus show the keys bound.
- **Editing** with multiple cursors (⌘D, ⇧⌘L, ⌥⌘↑↓, ⌥-click), VS Code's line commands, brackets
  and quotes that close themselves, auto-indent, comment toggling, whole-line copy and paste,
  undo that restores cursors, and IME input.
- **Syntax highlighting** with tree-sitter for Rust, TypeScript, TSX, JavaScript, JSX, JSON,
  JSONC, YAML and TOML, from Kil's five themes.
- **Language servers** for the same languages: diagnostics (pushed or pulled), completion,
  hover, go to definition, Format Document. TypeScript uses TypeScript 7's own server.
- **Find and replace**, **Go to File**, the **Command Palette**, **Go to Line**, Back and
  Forward.
- **Files**: an explorer, tabs, atomic saves that keep permissions, group, ACLs, extended
  attributes, links and line endings (read-only files are refused), prompts before anything
  unsaved is closed, reloading files changed on disk, and the last session reopened at
  launch.
