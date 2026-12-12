#!/bin/bash
# Build the same Finder bundle locally and in the release workflow.
set -euo pipefail

out=$HOME/ecran-comun
if [[ $# == 2 && $1 == --out && -n $2 ]]; then
  out=$2
elif [[ $# != 0 ]]; then
  echo "usage: EC_SIGN=adhoc scripts/macos/build-bundle.sh [--out DIR]" >&2
  exit 2
fi
if [[ "${EC_SIGN:-}" != adhoc ]]; then
  echo "Set EC_SIGN=adhoc to build a local app. You may need to grant permissions again after rebuilding." >&2
  exit 2
fi
mkdir -p "$out"
app="$(cd "$out" && pwd)/Ecran comun.app"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"
. scripts/macos/env.sh
cargo build --release --locked -p ecran-comun -p ec-app

icon_dir=$(mktemp -d)
trap 'rm -rf "$icon_dir"' EXIT
iconset=$icon_dir/AppIcon.iconset
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$iconset"
bin=${CARGO_TARGET_DIR:-target}/release
cp "$bin/ecran-comun" "$bin/ecran-comun-app" "$app/Contents/MacOS/"
plist=$app/Contents/Info.plist
cp scripts/macos/Info.plist "$plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion ${EC_BUILD:-1}" "$plist"
plutil -lint "$plist"
test "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$plist")" = app.ecrancomun
test "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$plist")" = ecran-comun
for size in 16 32 128 256 512; do
  cp "assets/icon/ecran-comun-$size.png" "$iconset/icon_${size}x${size}.png"
  cp "assets/icon/ecran-comun-$((size * 2)).png" "$iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"
cp LICENSE NOTICE crates/ec-app/ui/fonts/*-OFL.txt "$app/Contents/Resources/"
codesign --force --timestamp=none -s - --identifier app.ecrancomun.menu "$app/Contents/MacOS/ecran-comun-app"
codesign --force --timestamp=none -s - --identifier app.ecrancomun "$app"
codesign --verify --strict --verbose=2 "$app/Contents/MacOS/ecran-comun-app"
codesign --verify --strict --verbose=2 "$app"
echo "Built $app"
