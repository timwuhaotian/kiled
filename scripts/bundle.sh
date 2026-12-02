#!/bin/sh
# Assembles Kiled.app around the cargo binary, with the icon from packaging/app-icon.png and the
# third-party license notices from packaging/THIRD-PARTY-LICENSES.html (made by cargo-about; see
# about.toml).
# Usage: scripts/bundle.sh [debug|release]   → prints the .app path
set -eu

profile="${1:-debug}"
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

case "$profile" in
  # --locked: the app is built from exactly the dependencies Cargo.lock records and CI audits.
  debug) cargo build --locked -p kiled ;;
  release) cargo build --locked --release -p kiled ;;
  *) echo "usage: $0 [debug|release]" >&2; exit 2 ;;
esac

out="target/$profile"
app="$out/Kiled.app"
version="$(cargo pkgid -p kiled | sed 's/.*[#@]//')"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$out/kiled" "$app/Contents/MacOS/kiled"
sed "s/__VERSION__/$version/g" packaging/Info.plist > "$app/Contents/Info.plist"

iconset="$out/AppIcon.iconset"
rm -rf "$iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" packaging/app-icon.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z "$double" "$double" packaging/app-icon.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"
cp packaging/THIRD-PARTY-LICENSES.html "$app/Contents/Resources/THIRD-PARTY-LICENSES.html"

# Ad-hoc seal for local runs; scripts/release.sh re-signs with Developer ID (DESIGN.md §11).
# Its output goes to stderr, not stdout, which callers read for the path; a failure still stops here.
codesign --force --sign - "$app" >&2
echo "$app"
