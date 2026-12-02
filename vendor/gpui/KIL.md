# gpui 0.2.2, as Kil uses it

This is [gpui](https://crates.io/crates/gpui) 0.2.2 (Apache-2.0, see `LICENSE-APACHE`) from
crates.io, with Kil's changes below (a fix for newer Rust, and trimmed default features). The
root `Cargo.toml` puts it in place of the published crate with `[patch.crates-io]`. The examples
were left out, and so were their `[[example]]` entries in `Cargo.toml`.

## The manifest change: defaults for a macOS-only fork

Upstream's default features are `font-kit`, `wayland`, `x11`, `windows-manifest`. Kiled runs on
macOS only, and the `wayland`/`x11` features enable root-level optional dependencies
(`blade-graphics`, `blade-macros`, `blade-util`, `bytemuck`) — unlike the rest of their dep
lists, which are `cfg`-gated to Linux — so a plain `cargo build` of Kiled compiled blade's whole
tree for a renderer whose module is only reached with `macos-blade` or on Linux.
`windows-manifest` only picks build.rs's Windows resource path, which never runs off Windows.

The defaults are now just `font-kit` (the macOS text system's rasterizer).
`crates/kiled/Cargo.toml`'s dev-dependencies still enable `test-support`, which re-enables
`wayland`/`x11` (and the blade tree) for test builds — harmless on macOS, and it can't be
avoided: `test-support` lists them.

`image` is `default-features = false` with `bmp`, `gif`, `jpeg`, `png`, `tiff` and `webp` —
exactly the codecs `src/elements/img.rs` and `src/platform.rs`'s clipboard `to_image_data`
decode on macOS (macOS's pasteboard probe tries Png/Jpeg/Tiff/Webp/Gif/Bmp). Upstream's
`default-formats` also pulled `avif` (`ravif` → the `rav1e` AV1 encoder), `exr`, `rayon` and
other codecs nothing in gpui can reach.

Every changed place is marked `Modified for Kil`, as in Kil's copy:

- `Cargo.toml`: `[features] default` and `[dependencies.image]`.

## The change: frames stop while a window has nothing to draw

gpui asks macOS for a frame at every refresh of the display (a `CVDisplayLink`) for as long as
a window is visible, and draws only when something changed. An idle Kil window therefore woke
the main thread 60–120 times a second, which was its whole idle CPU (0.33–0.40 %, DESIGN.md
§6.4, §13). Upstream gpui still works this way.

Now a window that has drawn, presented and run nothing for 8 frames in a row stops its display
link, and starts it again when it becomes dirty, when a callback is scheduled for the next frame
(`on_next_frame`, and with it `request_animation_frame`), or on input (so the scene is still
presented for the second after it, which keeps a ProMotion display from slowing down). The link
is stopped and started, never released, so no late callback can outlive it.

Every changed place is marked `Modified for Kil`:

- `src/platform.rs`: `PlatformWindow::frame_waker` and `pause_frames`, which do nothing by
  default, so only macOS changes.
- `src/platform/mac/window.rs`: the macOS window pauses and resumes its display link.
- `src/platform/mac/display_link.rs`: `start` and `stop` can be called again, keeping the
  dispatch source's resumes and suspends paired.
- `src/window.rs`: `WindowInvalidator` wakes the platform when the window becomes dirty; the
  request-frame callback counts idle frames and pauses; `on_next_frame` and `dispatch_event`
  wake it.

## The change: system quit asks first

Upstream gpui never answers `applicationShouldTerminate:`, so a quit from the Dock, a logout or
a restart, or `osascript -e 'quit app "Kiled"'` ended the app at once: an editor's unsaved
changes were lost without a prompt, which only its own Quit menu showed.

Now the app delegate answers it. `App::on_should_quit` registers a callback that runs on every
quit the system asks for. It returns `true` to quit now (`NSTerminateNow`);
`false` puts the quit on hold (`NSTerminateLater`), and the app must then call `App::quit`, which
replies YES, or `App::cancel_quit`, which replies NO. Both replies are sent from a later turn of
the run loop, so neither runs while the app state is borrowed, and a reply queued from inside
the callback still comes after the hold. While a quit is on hold, another request is refused
(`NSTerminateCancel`) without asking again, so the held one gets exactly one reply. An app that never calls `on_should_quit` quits as before.

The app's own `App::quit` is not asked about: when no system quit is on hold, it marks its
`terminate:` as the app's, and the delegate answers `NSTerminateNow` without the callback. The
app has decided already, and holding would hang it: `quit` sends `terminate:` from a block on
the main dispatch queue, which is serial, so while AppKit waited in its nested run loop no other
main-queue block (the prompt, the reply) could run.

On the test platform, `quit` and `cancel_quit` are counted, and `App::quit_calls` (test-support
only) returns the counts, so a test can check that a held quit gets exactly one answer.

Every changed place is marked `Modified for Kil`:

- `src/platform.rs`: `Platform::on_should_terminate` and `cancel_quit`, which do nothing by
  default, so the Linux and Windows platforms are unchanged; `Platform::quit_calls`
  (test-support).
- `src/app.rs`: `App::on_should_quit`, `App::cancel_quit`, and (test-support) `App::quit_calls`
  with its `QuitCalls`.
- `src/platform/mac/platform.rs`: the delegate's `applicationShouldTerminate:`, the held-quit
  flag, the app's-own-quit flag, and `quit` replying to a held quit instead of asking for a new
  one.
- `src/platform/test/platform.rs`: `quit` and `cancel_quit` count their calls.

To check it by hand: make a tab dirty, then quit from the Dock's menu: the save prompt shows;
Cancel keeps the app running, and quitting again prompts again. Don't Save quits. Do the same
with `osascript -e 'quit app "Kiled"'` and with Log Out (Cancel there stops the logout).

Besides, `src/taffy.rs` types two float literals (`0.0_f32`, `1.0_f32`): as a path dependency
gpui's warnings show, and Rust 1.94 warns that the untyped ones will become an error.

## Updating gpui

Copy the new version's crate from `~/.cargo/registry/src/*/gpui-<version>` here, without
`examples/` and its `[[example]]` entries, and carry the changes over by searching the old copy
for `Modified for Kil` — including the two in `Cargo.toml` (`[features] default` and
`[dependencies.image]`). Then measure idle CPU again as DESIGN.md §6.4 describes.
