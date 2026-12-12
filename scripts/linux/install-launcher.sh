#!/usr/bin/env bash
# Install from an extracted Linux release or from a local Cargo build.
set -euo pipefail

check_only=false
if [[ ${1:-} == --check ]]; then
  check_only=true
  shift
fi
if [[ $# -gt 1 || ${1:-} == -* ]]; then
  echo "Usage: $0 [--check] [binary-directory]" >&2
  exit 2
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
if [[ -f "$root/ecran-comun" || -f "$root/ecran-comun-app" ]]; then
  source_dir=$root
else
  source_dir=${CARGO_TARGET_DIR:-"$root/target"}/release
fi
source_dir=${1:-"$source_dir"}

# Check the actual dynamic dependencies before replacing any installed files.
# Both commands exit before creating a window, connecting or reading user state.
bundle_libs=
if [[ "$source_dir" -ef "$root" || -f "$source_dir/packaging/linux/ecran-comun.desktop" ]]; then
  bundle_libs=$source_dir/lib
  # A build machine's library path must not mask missing bundled libraries.
  unset LD_LIBRARY_PATH
  for library in libSDL3.so.0 libavcodec.so.63 libavfilter.so.12 libavutil.so.61; do
    if [[ ! -f "$bundle_libs/$library" ]]; then
      echo "Missing $bundle_libs/$library. Extract the complete Linux archive and try again." >&2
      exit 1
    fi
  done
fi
for binary in ecran-comun ecran-comun-app; do
  if [[ ! -x "$source_dir/$binary" ]]; then
    echo "Missing executable $source_dir/$binary. Extract the complete Linux archive or build both programs." >&2
    exit 1
  fi
  option=--help
  if [[ "$binary" == ecran-comun ]]; then option=--version; fi
  if ! "$source_dir/$binary" "$option" >/dev/null; then
    echo "Could not start $binary. No files were installed." >&2
    echo "Check the error above. For missing libraries, see the Linux installation guide (README.md in the archive)." >&2
    exit 1
  fi
done
if [[ "$check_only" == true ]]; then
  echo "Both Ecran comun programs loaded successfully. No files were installed."
  exit 0
fi

# Keep the two executables beside each other. In a release archive their RUNPATH
# also expects a private lib/ here. Never put bundled libraries in a system path.
prefix=$HOME/.local/lib/ecran-comun
bin=$HOME/.local/bin
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
desktop=$data/applications/ecran-comun.desktop
mkdir -p "$prefix" "$bin" "$data/applications"
if [[ -n "$bundle_libs" ]]; then
  mkdir -p "$prefix/lib"
  cp -a --remove-destination "$bundle_libs"/*.so.* "$prefix/lib/"
fi
for binary in ecran-comun ecran-comun-app; do
  install -m755 "$source_dir/$binary" "$prefix/$binary"
  ln -sfnT "$prefix/$binary" "$bin/$binary"
done
install -Dm644 "$root/assets/icon/ecran-comun.svg" "$data/icons/hicolor/scalable/apps/ecran-comun.svg"
install -Dm644 "$root/assets/icon/ecran-comun-256.png" "$data/icons/hicolor/256x256/apps/ecran-comun.png"

# Desktop launchers often have a shorter PATH than the interactive shell.
# Escape field codes and special characters in a quoted Exec argument.
exec_path=$(printf '%s' "$bin/ecran-comun-app" | sed 's/\\/\\\\\\\\/g; s/["`$]/\\\\&/g; s/%/%%/g')
while IFS= read -r line; do
  if [[ "$line" == Exec=* ]]; then
    printf 'Exec="%s"\n' "$exec_path"
  else
    printf '%s\n' "$line"
  fi
done < "$root/packaging/linux/ecran-comun.desktop" > "$desktop"
if command -v update-desktop-database >/dev/null; then
  update-desktop-database "$data/applications" || true
fi
echo "Installed Ecran comun. Open it from your application menu or run $bin/ecran-comun-app."
