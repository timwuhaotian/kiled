<p align="center">
  <img src="docs/icon.png" width="128" height="128" alt="Kiled app icon">
</p>

<h1 align="center">Kiled — Lightweight macOS Code Editor</h1>

[![CI](https://github.com/timwuhaotian/kiled/actions/workflows/ci.yml/badge.svg)](https://github.com/timwuhaotian/kiled/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![macOS 14+ · Apple silicon](https://img.shields.io/badge/macOS-14%2B%20%C2%B7%20Apple%20silicon-lightgrey)

**Kiled is a lightweight macOS code editor written in Rust** (13.5 MB installed, 4.8 MB
-download) and the sibling of the [Kil](https://github.com/timwuhaotian/kil) terminal. This
native Rust code editor edits code and does nothing else: no terminal, no extensions, no git
panel. It opens in a blink (~126 ms to first frame), uses no CPU while you think (0.00% idle),
answers a keystroke in 0.28 ms — all [measured](DESIGN.md#54-budgets-measured) on an M4 Pro —
and has VS Code's keys, so your fingers already know it.

<p align="center">
  <img src="docs/screenshot.png" width="1000" alt="Kiled: the explorer, three tabs, TypeScript with two errors underlined">
</p>

Kiled is built on [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) (Metal
rendering, the same copy Kil uses) and [tree-sitter](https://tree-sitter.github.io), with LSP
support through the language servers you already have: rust-analyzer, TypeScript 7, JSON, YAML
and taplo.

> **Status: early.** macOS only: Apple silicon, macOS 14 or later. It is tested on
> macOS 27.

## Size: a 13.5 MB lightweight code editor

Kiled is one binary and its icon: a 4.8 MB download, 13.5 MB installed — about 68× smaller
than VS Code and 20× smaller than Zed. Beside the editors you might be using, measured the
same way:

<p align="center">
  <img src="docs/size.svg" width="800" alt="Installed size: Kiled 13.5 MB, TextMate 38.8 MB, BBEdit 68.8 MB, Sublime Text 146 MB, Nova 234 MB, Zed 269 MB, VS Code 920 MB, Cursor 1,039 MB">
</p>

| Editor | Installed size | Built with |
|---|---|---|
| **Kiled** | **13.5 MB** | Native Rust (GPUI, Metal) |
| TextMate | 38.8 MB | Native macOS |
| BBEdit | 68.8 MB | Native macOS |
| Sublime Text | 146 MB | Native (C++) |
| Nova | 234 MB | Native macOS |
| Zed | 269 MB | Native Rust |
| VS Code | 920 MB | Electron |
| Cursor | 1,039 MB | Electron |

<sub>The size of each installed app, as Finder counts it, from the latest Apple silicon download on
its maker's site on 21 October 2026: Cursor 3.26.13, VS Code 1.143.0, Zed 1.24.4, Nova 14.1,
Sublime Text build 4215, BBEdit 16.0.3 and TextMate 2.0.23. Nova, Sublime Text, BBEdit and
TextMate ship only as universal apps, with Intel code too; without it they come to 135, 86, 47
and 28 MB.</sub>

## Features

- **VS Code's keys.** ⌘P, ⇧⌘P, ⌘D, ⌥↑↓, ⇧⌥↓, ⌘/, ⌘L, ⇧⌘K, ⌃G, F12, F8, ⇧⌥F, ⌘K ⌘W and the
  rest are where you expect them, and every one can be rebound.
- **Multiple cursors** with ⌘D, ⇧⌘L, ⌥⌘↑/↓ and ⌥-click. Every edit, copy and paste happens at
  each cursor.
- **Syntax highlighting** for Rust, TypeScript, TSX, JavaScript, JSX, JSON, YAML and TOML,
  incremental as you type and only for what is on screen. Other files open as plain text, and
  a minified file (a line over 20,000 characters) opens without highlighting, so it stays fast.
- **Language servers**: problems underlined as you type, completion, hover, go to definition
  (⌘-click or F12), Format Document. Kiled uses rust-analyzer, TypeScript's own server
  (TypeScript 7's `tsc --lsp`), vscode-json-language-server, yaml-language-server and
  taplo — whichever you have installed — tells you how to install one it can't find, and
  restarts one with **Restart Language Server**.
- **Find and replace** in the file, with case, whole word and regex; **Go to File** by fuzzy
  name or folder, each result showing its folder as a path (`src/`, `~/code/`) with the
  matched chars lit in it, the files you opened lately first, or any file on the Mac by
  a path typed step by step (`~/.ki` lists `.killi`, confirming a folder fills it in),
  or whole (`~/.npmrc`);
  the **Command Palette**, **Go to Line**, and Back and Forward across jumps.
- **The explorer manages files**: New File and New Folder named in place (a new file opens
  at once), F2 to rename, ⌘⌫ to move to the Trash. Renames take their open tabs with them,
  nothing on disk is ever overwritten, and a file with unsaved changes can't be trashed
  until it is saved or closed. Reveal in Finder, Copy Path and Copy Relative Path are in
  the File menu and the palette. Right-clicking a tab, an explorer entry or the editor
  opens its menu: closing tabs, copying paths, revealing in Finder, creating, renaming
  and trashing entries, and Cut, Copy, Paste and Select All.
- **Nothing unsaved is lost.** Closing a tab, opening another folder and quitting — from the
  Dock or by logging out too — ask first. A file changed on disk reloads if you hadn't touched
  it, saving over someone else's change asks, offering to reload instead, and a file deleted on
  disk keeps its tab, marked "(deleted)", until you save or close it. **Revert File** puts a
  file back as it is on disk, and Undo brings your edits back. Saves are atomic and keep
  permissions, ACLs, extended attributes, symlinks and line endings; read-only files are
  refused, a symlink pointed elsewhere since you opened it is never written through, and binary
  files are never opened as text.
- **Comes back** with the folder, the tabs, their cursors and the window where you left them.
- **Updates itself, quietly.** Kiled checks for a new release at launch and every six hours,
  downloads it in the background, checks its checksum, Developer ID signature and Apple
  notarization, and installs it when you quit, checking it once more first.
- **Fast, and idle means idle**: 0.00% CPU at rest, a keystroke in 0.28 ms even in a
  50,000-line file, first frame in ~126 ms ([measured](DESIGN.md#54-budgets-measured) on an
  M4 Pro).
- **Kil's five themes** (Night, Paper, Fjord, Ember, Dusk): code is colored from the same
  palettes as a Kil pane.

## Install

Download [`Kiled-arm64.dmg`](https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/Kiled-arm64.dmg),
open it, and drag **Kiled** to **Applications**. The app is signed with a Developer ID and
notarized by Apple. From then on it keeps itself up to date: a new release is installed when
you quit Kiled, and **Kiled ▸ Check for Updates…** checks right away, in a small window that
shows the download and offers **Restart Now** or **Later** (or **Try Again** if the check
failed); once a release is ready, the menu item reads **Restart to Update** (turn automatic
updates off in **Settings ▸ Updates**). `releases/` also holds the DMG's `.sha256`:

```sh
shasum -a 256 -c Kiled-arm64.dmg.sha256
```

### Language servers

Kiled finds servers where your shell would (it asks your login shell for its `PATH`), or runs
the command you give in `[servers]`. Only when one isn't on your `PATH` does it look in the open
folder's own `node_modules/.bin`, and never for a file opened outside a folder. Install the
ones for the languages you use:

| Language | Server | Install |
|---|---|---|
| Rust | rust-analyzer | `rustup component add rust-analyzer` |
| TypeScript, JavaScript | TypeScript 7's own server | `npm install -g typescript` (or in the project) |
| JSON | vscode-json-language-server | `npm install -g vscode-langservers-extracted` |
| YAML | yaml-language-server | `npm install -g yaml-language-server` |
| TOML | taplo | `brew install taplo` |

With TypeScript 6 or older, install `typescript-language-server` too; Kiled uses it when
TypeScript's own server isn't there. The status bar names the server for the file in front
and says what is wrong when one doesn't start.

## Build from source

You need:
- A Mac with Apple silicon.
- **Xcode** with its Metal toolchain: GPUI compiles its shaders at build time.
- **Rust 1.94** or later (`rustup` is easiest).

```sh
git clone https://github.com/timwuhaotian/kiled.git
cd kiled
cargo run -p kiled --release -- ~/code/my-project   # run it straight from the build
```

To get a `Kiled.app` with its icon and Info.plist, and install it:

```sh
scripts/bundle.sh release            # → target/release/Kiled.app (ad-hoc signed)
ditto target/release/Kiled.app /Applications/Kiled.app
```

### Making a release (maintainers)

Releases are built, signed and notarized locally and committed under `releases/`; CI only
checks pull requests and `main`. [`RELEASING.md`](RELEASING.md) has the steps; the build itself
is `scripts/release.sh` → `releases/Kiled-arm64.dmg` + `.sha256` + `manifest.toml` and
`latest.toml`, which installed copies read to find the update.

## Using Kiled

Open a folder or files with **⌘O**, by dropping them on the window or the Dock icon, with
Finder's **Open With**, or from a terminal with `open -a Kiled .`.

| Keys | Action |
|---|---|
| `⌘P` / `⇧⌘P` / `⌃G` | Go to file / command palette / go to line |
| `⌘D` / `⇧⌘L` / `⌥⌘↑↓` | Add next occurrence / select all occurrences / add cursor above, below |
| `⌥↑↓` / `⇧⌥↑↓` / `⇧⌘K` | Move lines / copy lines / delete lines |
| `⌘/` / `⌘]` `⌘[` / `⌘L` | Toggle comment / indent, outdent / select line |
| `⌘F` / `⌥⌘F` / `⌘G` `⇧⌘G` | Find / replace / next, previous match |
| `F12`, `⌘`-click / `⌃-` `⌃⇧-` | Go to definition / back, forward |
| `⌃Space` / `⌘K ⌘I` / `⇧⌥F` | Suggest / hover / format document |
| `F8` / `⇧F8` | Next / previous problem |
| `⌘N` / `⌘S` / `⇧⌘S` / `⌥⌘S` | New file / save / save as / save all |
| `⌘W` / `⌘K ⌘W` / `⌘K U` / `⇧⌘T` | Close (the window, with no tabs) / close all / close saved / reopen closed editor |
| In the explorer: `F2` / `⌘⌫` | Rename / move to Trash |
| `⌃⇥`, `⌥⌘→` / `⌃1`…`⌃9` | Next editor / editor by position |
| `⌘B` / `⇧⌘E` | Toggle sidebar / show explorer |
| `⌘=` / `⌘-` / `⌘0` | Zoom in / out / reset |
| `⌘,` / `⌘K ⌘S` | Settings / keyboard shortcuts file |

The full list is in **Settings ▸ Keyboard** and the Command Palette, and in
[`DESIGN.md`](DESIGN.md#8-input-and-keymap).

**Rebinding is in the app**, as in Kil. **Settings ▸ Keyboard** lists every command and its
keys. Click a shortcut, press the new one, and it is saved and applied at once — the old keys
stop working, a key another command already has is refused by name, a key that just types
(`a`, Space) needs ⌘, ⌃, ⌥ or fn, Escape cancels, and **Reset** brings the default back. The
whole Settings window works from the keyboard: Tab moves between controls, Space or Enter
presses one.

**`~/.config/kiled/keymap.toml`** overrides any default, two-stroke keys included, and is what
the recorder writes. **⌘K ⌘S** opens it in Kiled, creating a commented template the first
time. Unknown keys or commands show up in a notice, and the valid entries still apply. It is
re-read when the window regains focus, and the menus then show the new keys.

```toml
[bindings]
"cmd-shift-d" = "add_next_occurrence"
"ctrl-tab"    = "unbind"
```

**`~/.config/kiled/config.toml`** (`$XDG_CONFIG_HOME` is respected):

```toml
theme = "night"            # night, paper, fjord, ember or dusk
font_family = "Menlo"
font_size = 13.0
tab_size = 4               # for files that don't show their own indentation
insert_spaces = true
cursor_blink = true
sidebar_opacity = 0.8      # 0–1; leave out for the default
auto_update = true         # check, download and install updates when Kiled quits

[servers]                  # replace a language server's command, or turn it off
rust-analyzer = ["/opt/homebrew/bin/rust-analyzer"]
taplo = []
```

A key Kiled doesn't know is named in a notice and skipped; the rest of the file still
applies.

**`~/Library/Application Support/kiled/session.toml`** holds what the next launch reopens.

## How it works

```
crates/
├─ kiled-core/  no UI: the text (a rope), selections, undo and every editing command, the
│               tree-sitter syntax, search, files on disk, and the language server client.
│               Unsafe code is three Darwin calls in src/sys.rs, each with a SAFETY comment.
└─ kiled/       the GPUI app: window, editor element, find, Quick Open, explorer, keymap,
                settings, and the window's language servers.
vendor/gpui/    GPUI 0.2.2 with Kil's one change: an idle window stops asking for frames.
```

- Each edit is one transaction: the rope, the syntax tree (edited, then reparsed
  incrementally), the diagnostics and the language server's change log move together, so
  they can't disagree about the text.
- Only the lines on screen are highlighted and laid out, on a grid like Kil's, so wide and
  fallback glyphs never push code out of its columns.
- Each language server runs in a process group of its own. Stopping one gives it a second,
  kills the group, and only then reaps it, so whatever it started ends with it, and nothing
  outlives Kiled.
- [`DESIGN.md`](DESIGN.md) has the full design: acceptance criteria, the text model, the
  measured budgets, the LSP and process rules, and the tests behind each claim.

## Development

```sh
cargo test --workspace --locked                              # unit and GPUI tests
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo +nightly fmt --all                                     # rustfmt.toml uses nightly options
cargo test --release -p kiled-core --test latency -- --ignored --nocapture   # typing latency
cargo test -p kiled-core --test servers -- --ignored         # against installed servers
```

Contributions are welcome: see [`CONTRIBUTING.md`](CONTRIBUTING.md) and the
[code of conduct](CODE_OF_CONDUCT.md). Report security issues privately, as
[`SECURITY.md`](SECURITY.md) describes. Changes are listed in [`CHANGELOG.md`](CHANGELOG.md).

## FAQ

**What is Kiled?**
Kiled is a lightweight, native macOS code editor written in Rust. It edits code and nothing
else — no terminal, no extensions, no git panel — with VS Code keybindings, tree-sitter
highlighting and LSP support, in a 13.5 MB install.

**How big is Kiled?**
4.8 MB to download, 13.5 MB installed: one binary and its icon. That is about 68× smaller
than VS Code (920 MB), 20× smaller than Zed (269 MB) and 11× smaller than Sublime Text
(146 MB), each measured as Finder counts its installed app (see [Size](#size-a-135-mb-lightweight-code-editor)).

**How is Kiled different from VS Code?**
Kiled is a native Rust app, not Electron: ~68× smaller, ~126 ms to its first frame, 0% CPU
when idle. The trade is scope — no extensions, terminal or git panel — while the keys stay
VS Code's, so switching costs nothing.

**How is Kiled different from Zed?**
Both are native Rust editors, but Kiled is ~20× smaller (13.5 MB vs 269 MB) and deliberately
does less: no collaboration, no AI assistant, no extensions. VS Code's keys are the defaults.

**How is Kiled different from Sublime Text?**
Kiled is ~11× smaller (13.5 MB vs 146 MB), free and MIT-licensed, with LSP diagnostics,
completion, hover, go to definition and formatting built in rather than added through
packages.

**Which language servers does Kiled support?**
rust-analyzer (Rust), TypeScript 7's own server (TypeScript/JavaScript),
vscode-json-language-server (JSON), yaml-language-server (YAML) and taplo (TOML) — whichever
you have installed. You get problems underlined as you type, completion, hover, go to
definition and Format Document; a missing server shows how to install it.

**Does Kiled use VS Code keybindings?**
Yes. ⌘P, ⇧⌘P, ⌘D, ⌥↑↓, ⌘/, F12, F8, ⇧⌥F and the rest are the defaults, and every command can
be rebound in Settings ▸ Keyboard or `~/.config/kiled/keymap.toml`.

**What platforms does Kiled run on?**
macOS 14 or later on Apple silicon only. No Intel, Windows or Linux builds, and no Mac App
Store version.

**Is Kiled free and open source?**
Yes. Kiled is MIT-licensed; GPUI is Apache-2.0, tree-sitter and its grammars MIT.

## License

[MIT](LICENSE). GPUI is Apache-2.0; tree-sitter and its grammars are MIT. The notices of every
crate Kiled is built from ship in the app
(`Kiled.app/Contents/Resources/THIRD-PARTY-LICENSES.html`) and are in
[`packaging/THIRD-PARTY-LICENSES.html`](packaging/THIRD-PARTY-LICENSES.html).
