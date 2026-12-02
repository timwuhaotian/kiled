#!/bin/sh
# Builds Kiled, signs it with Developer ID, notarizes and staples it, and packs it in a DMG under
# releases/, which git tracks (DESIGN.md §11). Run locally; CI never builds releases.
# Usage: scripts/release.sh   → releases/Kiled-arm64.dmg (+ .sha256, manifest.toml, latest.toml),
# replacing the last release: downloads are always the latest, and the version is only for us
# (Info.plist, git history) and for the updater in every installed Kiled (DESIGN.md §13). Kiled
# after 0.0.14 reads manifest.toml (version, sha256, the DMG's url) and falls back to latest.toml;
# earlier copies read only latest.toml, whose two-key format must never change.
# Everything is built and notarized in target/release/dist; releases/ changes only at the very
# end, once Apple has accepted both the app and the DMG, so a failed run leaves the last release
# intact.
#
# Before the long build it checks what RELEASING.md asks for: on main, nothing uncommitted but the
# release's own edits (Cargo.toml, Cargo.lock, CHANGELOG.md, README.md, docs/website-seo.md, the license notices), a
# bumped version with its CHANGELOG.md heading, and README.md's download link.
#
# Signing: KILED_SIGN_IDENTITY, default "Developer ID Application" (the one such identity in the
# login keychain).
# Notarization credentials, the first of:
#   KILED_NOTARY_KEY, KILED_NOTARY_KEY_ID, KILED_NOTARY_ISSUER   an App Store Connect API key
#   KILED_NOTARY_PROFILE   a `xcrun notarytool store-credentials` profile
#   the `asc` CLI's stored App Store Connect key, if `asc` is installed
#   the notarytool profile `kil-notary` (shared with Kil: same team)
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

identity="${KILED_SIGN_IDENTITY:-Developer ID Application}"
work="target/release/dist"

# Submits $1 and waits; fails unless Apple accepts it.
notarize() {
  if [ -n "${KILED_NOTARY_KEY:-}" ]; then
    result="$(xcrun notarytool submit "$1" --key "$KILED_NOTARY_KEY" --key-id "$KILED_NOTARY_KEY_ID" \
      --issuer "$KILED_NOTARY_ISSUER" --wait --output-format json)"
  elif [ -z "${KILED_NOTARY_PROFILE:-}" ] && command -v asc >/dev/null; then
    result="$(asc notarization submit --file "$1" --wait)"
  else
    result="$(xcrun notarytool submit "$1" --keychain-profile "${KILED_NOTARY_PROFILE:-kil-notary}" \
      --wait --output-format json)"
  fi
  echo "$result"
  # JSON spacing differs between notarytool and asc.
  if ! printf '%s\n' "$result" | grep -Eq '"status"[[:space:]]*:[[:space:]]*"Accepted"'; then
    echo "notarization of $1 was not accepted" >&2
    exit 1
  fi
}

fail() {
  echo "$1" >&2
  exit 1
}

dmg="releases/Kiled-arm64.dmg"

# Preflight, before the long build and notarization.
[ "$(git rev-parse --abbrev-ref HEAD)" = main ] || fail "releases are made on main (RELEASING.md)"
dirty="$(git status --porcelain --untracked-files=no | cut -c4- |
  grep -vxE 'Cargo\.toml|Cargo\.lock|CHANGELOG\.md|README\.md|docs/website-seo\.md|packaging/THIRD-PARTY-LICENSES\.html' || true)"
[ -z "$dirty" ] || fail "commit or discard these first (RELEASING.md step 1):
$dirty"
# A bumped Cargo.toml reaches the lock only through cargo; the build below is --locked.
cargo update --workspace --quiet
version="$(cargo pkgid -p kiled | sed 's/.*[#@]//')"
last="$(sed -n 's/^version = "\(.*\)"$/\1/p' releases/latest.toml 2>/dev/null || true)"
[ "$version" != "$last" ] || fail "Cargo.toml still says $version, the last release; bump it (RELEASING.md step 2)"
grep -q "^## $version — " CHANGELOG.md || fail "CHANGELOG.md has no \"## $version — YYYY-MM-DD\" heading (RELEASING.md step 3)"
# README's download link must give this file.
link="https://raw.githubusercontent.com/timwuhaotian/kiled/main/$dmg"
grep -qF "($link)" README.md || fail "README.md must link the release as $link"

# The notices the app carries, current with Cargo.lock (about.toml).
command -v cargo-about >/dev/null ||
  fail "cargo-about is missing: cargo install cargo-about --locked --features cli"
cargo about generate --locked -o packaging/THIRD-PARTY-LICENSES.html about.hbs

rm -rf "$work"
mkdir -p "$work/dmg"
# To a file, not a pipe: a pipe would hide the build's failure behind the last command's status.
sh scripts/bundle.sh release > "$work/bundle.out"
app="$(tail -n 1 "$work/bundle.out")"
[ -d "$app" ] || fail "scripts/bundle.sh made no app (it printed \"$app\")"
codesign --force --timestamp --options runtime \
  --entitlements packaging/kiled.entitlements \
  --sign "$identity" "$app"
codesign --verify --strict --verbose=2 "$app"

# The app first, so a copy dragged out of the DMG carries its own ticket, even offline.
ditto -c -k --keepParent "$app" "$work/Kiled.zip"
notarize "$work/Kiled.zip"
xcrun stapler staple "$app"

ditto "$app" "$work/dmg/Kiled.app"
ln -s /Applications "$work/dmg/Applications"
built="$work/$(basename "$dmg")"
hdiutil create -volname "Kiled" -srcfolder "$work/dmg" -fs HFS+ -format UDZO "$built"
codesign --force --timestamp --sign "$identity" "$built"
notarize "$built"
xcrun stapler staple "$built"

spctl --assess --type execute --verbose=2 "$app"
spctl --assess --type open --context context:primary-signature --verbose=2 "$built"
(cd "$work" && shasum -a 256 "$(basename "$built")" > "$(basename "$built").sha256")
sum="$(awk '{print $1}' "$built.sha256")"
printf 'version = "%s"\nsha256 = "%s"\n' "$version" "$sum" > "$work/latest.toml"
# The DMG's URL is the README's link for now; the field lets a later release move the DMG.
printf 'version = "%s"\nsha256 = "%s"\nurl = "%s"\n' "$version" "$sum" "$link" > "$work/manifest.toml"

# Accepted: only now does the release replace the last one. The manifests go last, so they never
# name a DMG that isn't there yet.
mkdir -p releases
mv -f "$built" "$dmg"
mv -f "$built.sha256" "$dmg.sha256"
mv -f "$work/manifest.toml" releases/manifest.toml
mv -f "$work/latest.toml" releases/latest.toml
echo "$dmg ($version)"
