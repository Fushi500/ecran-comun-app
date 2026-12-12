# Contributing to Ecran comun

[Report a bug](https://github.com/Fushi500/ecran-comun-app/issues) with the app version, host
and viewing devices, connection type, steps to reproduce, and what you expected. For
sensitive reports, follow [SECURITY.md](SECURITY.md). Remove IP addresses, device names,
PINs, QR codes, clipboard contents and personal screen content from logs and screenshots.

This is a personal project. Issue reports are welcome. There is no guaranteed review
schedule for outside patches. For a substantial change, discuss the intended behavior in
an issue first. Keep each patch focused and include a regression test where practical.

## Build from source

Use Git, rustup and a C toolchain. The root `rust-toolchain.toml` selects Rust, rustfmt
and Clippy. Run commands from the repository root.

### Linux

Build on x86_64 with CMake, pkg-config, FFmpeg 9 development files (libavcodec 63,
libavutil 61, libavfilter), SDL 3, VA-API, libdrm, GBM, EGL, GLES, XKB, PulseAudio,
WebKitGTK 4.1, Ayatana AppIndicator and librsvg. The
[Linux CI action](.github/actions/linux-dependencies/action.yml) lists Ubuntu packages
and the exact FFmpeg and SDL builds. Older distribution FFmpeg libraries may have
incompatible ABIs.

```sh
cargo build --release --locked -p ecran-comun -p ec-app
./target/release/ecran-comun --version
./target/release/ecran-comun-app
```

Run `scripts/linux/install-launcher.sh` to install both programs and a desktop entry for
your user. It replaces the existing Ecran comun commands in `~/.local/bin`. On Arch,
`(cd packaging/arch && makepkg -s)` builds a package directly from this checkout.

### macOS

Use an Apple Silicon Mac, Xcode command line tools and Homebrew.

```sh
brew install opus
. scripts/macos/env.sh
EC_SIGN=adhoc scripts/macos/build-bundle.sh --out bundle
open "bundle/Ecran comun.app"
```

See the [macOS guide](scripts/macos/README.md) for permissions and login options.

### Android

Use JDK 17, Android SDK 36, Build Tools 36.0.0, NDK 28.2.13676358 and CMake.
Set `ANDROID_HOME` to the SDK location. These commands build for ARM64 and x86_64
on Linux. The Android app requires Android 10 or later.

```sh
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
cargo ndk -t arm64-v8a -t x86_64 -P 29 -o android/app/src/main/jniLibs \
  build --release --locked -p ec-android
licenses=android/app/src/main/assets/licenses
cp LICENSE NOTICE "$licenses/"
python3 scripts/dependency-notices.py aarch64-linux-android > "$licenses/THIRD_PARTY.txt"
(cd android && ./gradlew --no-daemon testDebugUnitTest assembleDebug)
python3 scripts/check-android-package.py android/app/build/outputs/apk/debug/app-debug.apk
```

The APK is at `android/app/build/outputs/apk/debug/app-debug.apk`. Build the Rust
libraries before assembling the APK. A Gradle-only build can pass unit tests without
containing the native viewer. A debug APK and a signed release may use different
signatures. Use a test device or profile for development.

## Verify a change

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
./target/debug/ecran-comun --help
```

For menu changes, run the [Playwright checks](crates/ec-app/ui-dev/README.md)
with Node.js and npm. They use sample devices in memory. Install the test tools
once, then rerun the last command after each change.

```sh
npm install --prefix crates/ec-app/ui-dev --no-package-lock --no-save playwright@1.65.2
crates/ec-app/ui-dev/node_modules/.bin/playwright install chromium
node crates/ec-app/ui-dev/workflows.cjs
```

For installer changes, run `scripts/linux/test-launcher.sh "$PWD/target/debug"`.
It runs twice in a temporary home. For changes to screen sharing, test the actual
[connection and second-screen flow](docs/setups.md), including disconnecting and
returning to the local desktop. Say which operating systems, GPUs and connections
you tested. The [Linux video and reconnect checks](docs/testing.md) cover
pairing, frame delivery, packet loss and GPU rendering separately from the default suite.

## Find the relevant code

| Area | Source |
| --- | --- |
| App, tray and shared web UI | [ec-app](crates/ec-app) |
| Host and station | [ec-host](crates/ec-host), [ec-client](crates/ec-client) |
| Capture, audio and input | [ec-platform](crates/ec-platform), [ec-linux-media](crates/ec-linux-media) |
| Pairing and transport | [ec-core](crates/ec-core), [ec-proto](crates/ec-proto), [protocol](docs/protocol.md) |
| Android | [Kotlin app](android/app), [native core](crates/ec-android) |

Code is distributed under [GPL-3.0-only](LICENSE). Keep upstream headers, license texts
and [NOTICE](NOTICE) current when adding dependencies, fonts or adapted code.
