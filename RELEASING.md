# Releasing Kiled

Maintainers build, sign and notarize releases locally; CI never builds them. Users always get
one file, [`Kiled-arm64.dmg`](https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/Kiled-arm64.dmg),
and never see a version number: versions are for us (`Cargo.toml`, Info.plist, `CHANGELOG.md`,
commit messages). Installed copies read the manifests beside it to update themselves
(DESIGN.md §13):

- `releases/manifest.toml`: `version`, `sha256` and `url`, the DMG's address. Kiled releases after
  0.0.14 read it first; it ignores keys it doesn't know, so later releases may add some.
- `releases/latest.toml`: `version` and `sha256` only. Kiled 0.0.14 and earlier read only this
  file, with the DMG at the fixed `releases/Kiled-arm64.dmg`, and refuse any other key: its
  format and that path never change. Newer copies fall back to it when `manifest.toml` is
  missing or unreadable.

A release, in order. "Patch" means bumping the last number (0.0.4 → 0.0.5).

1. **Start clean and green.** Everything to ship is committed on `main`, and these pass:
   ```sh
   cargo +nightly fmt --all --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --locked
   ```
   With Homebrew's `cargo` first on `PATH`, `+nightly` isn't understood; use
   `rustup run nightly cargo fmt --all --check` instead.
2. **Bump the version** in the root `Cargo.toml` (`[workspace.package] version`). Step 5
   brings `Cargo.lock` along (`cargo update --workspace`) before its `--locked` build.
3. **Changelog.** In `CHANGELOG.md`, put a `## x.y.z — YYYY-MM-DD` heading under
   `## Unreleased`, so the release takes its entries and `Unreleased` starts empty.
4. **README.** It must describe what this release does: features, keys, config. Keep its
   download link exactly `https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/Kiled-arm64.dmg`
   (step 5 refuses to start otherwise), and put no version number in it. Move the version in
   [`docs/website-seo.md`](docs/website-seo.md) along with it.
5. **Build:** `scripts/release.sh`. It first refuses to start unless you are on `main`, nothing
   but the edits of steps 2–4 is uncommitted, the version differs from `releases/latest.toml`'s
   and `CHANGELOG.md` has its heading. It regenerates the license notices
   (`packaging/THIRD-PARTY-LICENSES.html`, with [cargo-about](https://github.com/EmbarkStudios/cargo-about):
   `cargo install cargo-about --locked --features cli`; `about.toml` lists the accepted
   licenses), builds with `--locked`, signs with Developer ID and the hardened runtime,
   notarizes and staples the app, then the DMG, and checks both with `spctl`, all in
   `target/release/dist`. Only then does it move the DMG, its `.sha256`,
   `releases/manifest.toml` and `releases/latest.toml` (the version, checksum and DMG URL every
   installed Kiled's updater reads) into `releases/`; a failed run leaves the last release as it was. It fails unless Apple accepts
   both. Notarization takes a few minutes; credentials are described at the top of the script.
6. **Install it here**, from the DMG, as a user would get it:
   ```sh
   mnt=$(hdiutil attach -nobrowse -readonly releases/Kiled-arm64.dmg | awk -F'\t' '/\/Volumes\//{print $NF}')
   rm -rf /Applications/Kiled.app && ditto "$mnt/Kiled.app" /Applications/Kiled.app
   hdiutil detach -quiet "$mnt"
   defaults read /Applications/Kiled.app/Contents/Info.plist CFBundleShortVersionString
   spctl -a -vv /Applications/Kiled.app     # must say: Notarized Developer ID
   ```
   A running Kiled keeps its old code until it is quit and opened again.
7. **Commit** on `main`, everything at once (version, lock, changelog, README, license notices,
   DMG, sha256, `manifest.toml`, `latest.toml`), as `Kiled x.y.z: <what changed, briefly>`, with a body listing
   the changes and the notarization result. Then tag it, so every release can be found and
   rebuilt later even though `releases/` only holds the last one:
   ```sh
   git tag -a vx.y.z -m "Kiled x.y.z"
   ```
8. **Push** `main` and the tag, and check that CI passes and the download link serves the new DMG:
   ```sh
   git push origin main vx.y.z
   curl -sIL https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/Kiled-arm64.dmg | grep -i content-length
   ```
   The length matches `stat -f %z releases/Kiled-arm64.dmg`. Installed copies of Kiled find
   the release within six hours, or at their next launch, and install it when they quit.
   GitHub serves raw files through a cache for about five minutes after a push, so until then
   **Check for Updates…** may still say Kiled is up to date.

## Bad release

Installed copies only ever move to a *higher* version (`is_newer` in `update.rs`), so a bad
release can't be taken back by restoring the previous DMG and manifests: copies that
already updated would stay on the bad one. Fix forward instead, with a new patch version:

1. **Revert or fix on `main`**: `git revert <bad commits>` for the quickest safe release (never
   rewrite pushed history; the DMG the updater fetches lives in it), or a fix with its test.
2. **Release it as the next patch** (x.y.z+1) with the steps above. Its `CHANGELOG.md` entry says
   what was wrong in x.y.z and that x.y.z+1 replaces it.
3. Installed copies find it within six hours or at their next launch, like any release. Copies
   that can't start any more (a crash at launch) can't update themselves: say in the release
   notes and the issue to download the DMG again from the README's link.

Tags stay: `vx.y.z` keeps marking what was shipped, bad or not.
