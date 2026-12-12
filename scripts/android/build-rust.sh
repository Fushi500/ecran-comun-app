#!/usr/bin/env bash
# Build libec_android.so (release) for arm64-v8a and x86_64 into the Android app's jniLibs.
# Needs cargo-ndk, the two Rust Android targets and NDK 28.2. Low priority and two build
# jobs, so a live machine keeps its headroom.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
export PATH="$HOME/.cargo/bin:$PATH"
# shellcheck source=scripts/android/env.sh
. "$root/scripts/android/env.sh"
out="${JNI_LIBS_DIR:-$root/android/app/src/main/jniLibs}"

mkdir -p "$out"
cd "$root"
nice -n 19 ionice -c3 env CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -t x86_64 -P 29 -o "$out" build -p ec-android --release
ls -l "$out"/*/libec_android.so
