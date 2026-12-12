#!/usr/bin/env bash
# Build the debug APK: the Rust library first (build-rust.sh), then Gradle. Everything at
# low priority with capped Gradle workers and heaps, so a live machine keeps its headroom.
# Cargo and Gradle never run at the same time.
#
# EC_GRADLE_LOCK=<file>: hold this lock (flock) around the Gradle calls only, not during the
# Rust build. CI sets it when several Gradle builds share one GRADLE_USER_HOME.
#
# EC_BUILD + EC_COMMIT (a release build): the APK's versionCode is EC_BUILD and its
# versionName 0.1.0+b<EC_BUILD>.<commit>; the script checks the versionCode in the APK.
# EC_ANDROID_KEYSTORE=<file>: sign with this keystore (the debug keystore's passwords and
# alias). Every update must carry the same key, or Android refuses it.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# JAVA_HOME, ANDROID_HOME, GRADLE_USER_HOME, ANDROID_NDK_HOME: see scripts/android/env.sh.
# shellcheck source=scripts/android/env.sh
. "$root/scripts/android/env.sh"
if [ -z "${JAVA_HOME:-}" ] && ! command -v java >/dev/null 2>&1; then
  echo "No JDK found (a JDK 17 is needed): set JAVA_HOME, put it in scripts/android/env.local.sh, or put java on PATH" >&2
  exit 1
fi

"$root/scripts/android/build-rust.sh"

cd "$root/android"
echo "sdk.dir=$ANDROID_HOME" > local.properties
gradle_locked() {
  if [ -n "${EC_GRADLE_LOCK:-}" ]; then
    flock "$EC_GRADLE_LOCK" "$@"
  else
    "$@"
  fi
}
status=0
gradle_locked nice -n 19 ionice -c3 ./gradlew --console=plain assembleDebug || status=$?
gradle_locked ./gradlew --stop >/dev/null || true
if [ "$status" -ne 0 ]; then
  exit "$status"
fi

mkdir -p out
apk="$root/android/out/ecran-comun-debug.apk"
cp app/build/outputs/apk/debug/app-debug.apk "$apk"
if [ -n "${EC_BUILD:-}" ]; then
  aapt2="$(find "$ANDROID_HOME/build-tools" -mindepth 2 -maxdepth 2 -name aapt2 | sort -V | tail -n 1)"
  [ -n "$aapt2" ] || { echo "no aapt2 under $ANDROID_HOME/build-tools to check the versionCode" >&2; exit 1; }
  code="$("$aapt2" dump badging "$apk" | sed -n "s/^package: .*versionCode='\([0-9]*\)'.*/\1/p")"
  if [ "$code" != "$((10#$EC_BUILD))" ]; then
    echo "the APK has versionCode '$code', expected $EC_BUILD" >&2
    exit 1
  fi
  echo "versionCode $code"
fi
echo "APK: $apk ($(du -h "$apk" | cut -f1), $(stat -c %s "$apk") bytes)"
