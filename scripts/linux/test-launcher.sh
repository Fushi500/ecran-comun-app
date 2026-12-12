#!/usr/bin/env bash
# Smoke test the actual installer in an empty home, including relocation and upgrade.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export HOME="$scratch/Test User" XDG_DATA_HOME="$scratch/share"
mkdir -p "$HOME"
"$here/install-launcher.sh" --check "$@"
test ! -e "$HOME/.local"
test ! -e "$XDG_DATA_HOME"
"$here/install-launcher.sh" "$@"
"$here/install-launcher.sh" "$@"
entry="$XDG_DATA_HOME/applications/ecran-comun.desktop"
if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$entry"; fi
grep -Fx "Exec=\"$HOME/.local/bin/ecran-comun-app\"" "$entry"
test -f "$XDG_DATA_HOME/icons/hicolor/scalable/apps/ecran-comun.svg"
test -x "$HOME/.local/bin/ecran-comun-app"
"$HOME/.local/bin/ecran-comun" --version
"$HOME/.local/bin/ecran-comun" station --help >/dev/null
"$HOME/.local/bin/ecran-comun-app" --help >/dev/null

# Either failed startup must preserve the working installation and explain why.
broken="$scratch/Broken build"
mkdir "$broken"
sha256sum "$HOME/.local/bin/ecran-comun"{,-app} "$entry" > "$scratch/installed"
for binary in ecran-comun ecran-comun-app; do
  for program in ecran-comun ecran-comun-app; do
    printf '#!/bin/sh\nexit 0\n' > "$broken/$program"
    chmod +x "$broken/$program"
  done
  printf '#!/bin/sh\necho "libmissing.so: cannot open shared object file" >&2\nexit 127\n' > "$broken/$binary"
  if "$here/install-launcher.sh" "$broken" 2>"$scratch/error"; then
    echo "Installer accepted a broken $binary" >&2
    exit 1
  fi
  grep -Fq 'libmissing.so' "$scratch/error"
  grep -Fq "Could not start $binary." "$scratch/error"
  sha256sum --check --quiet "$scratch/installed"
done

# System copies of SDL or FFmpeg must not hide an incomplete archive.
mkdir -p "$broken/packaging/linux" "$broken/lib"
touch "$broken/packaging/linux/ecran-comun.desktop"
if "$here/install-launcher.sh" --check "$broken" 2>"$scratch/error"; then
  echo "Installer accepted an incomplete library directory" >&2
  exit 1
fi
grep -Fq 'Extract the complete Linux archive' "$scratch/error"
