# shellcheck shell=bash
# Source at the repository root before a distributable build. Strip local paths
# from panic sites in Rust and C/C++ (including the bundled copy of Opus).
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=$HOME=/home/build --remap-path-prefix=$PWD=/source --remap-path-prefix=$CARGO_TARGET_DIR=/build"
map_flags="-ffile-prefix-map=$HOME=/home/build -ffile-prefix-map=$PWD=/source -ffile-prefix-map=$CARGO_TARGET_DIR=/build"
export CFLAGS="${CFLAGS:+$CFLAGS }$map_flags"
export CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }$map_flags"
unset map_flags
