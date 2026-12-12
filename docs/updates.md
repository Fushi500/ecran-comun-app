# Start at login and updates

## Manual updates

Download a newer version from [GitHub Releases](https://github.com/Fushi500/ecran-comun-app/releases).
Check the archive or APK against `SHA256SUMS` from the same release before installing it.
On Linux, use `sha256sum <file>`. On macOS, use `shasum -a 256 <file>`.

Stop sharing and close Ecran comun on the device before replacing the app. Keep its
configuration folder so that it remembers your devices. For an installed Linux release,
extract the new archive and rerun `scripts/linux/install-launcher.sh` inside it.
On macOS, replace the app at its existing path and check permissions. On Android,
install the updated APK over the previous release.

Public builds ship without an update verification key. Desktop `ecran-comun update status`
reports that automatic updates are off.

## Android downloads

The [Android APK](https://github.com/Fushi500/ecran-comun-app/releases/latest/download/ecran-comun-android.apk)
is signed with the project's Android release key. To check a download with the
Android SDK Build Tools, run `apksigner verify --print-certs ecran-comun-android.apk`.
The signer certificate SHA-256 digest should match this value.

```text
52b957864236bf882a3cc78e3ab222ef0ec5eabfdbf99d080f92a52dbe5dd80e
```

**Switching from a debug build?** If Android reports a signature conflict, uninstalling
the test app removes its settings and pairings. Make sure you can reach each host to
pair again before removing it. Revoke the old test device on each host. Future signed
releases install over the existing release.

### Check for an update

1. Open **Updates** on the home screen. Check the installed version and tap
   **Check for updates**. This sends a request to GitHub for the latest stable
   public release of this project. The public app never checks in the background.
2. If a newer APK is available, check the version and download size. Tap
   **Download APK**. Android manages the transfer and shows it in **Downloads**.
   A queued download can still fail. Check the system download notification.
3. Check the file against the release checksum and open it when you are ready.
   Installation is manual. Android requires a compatible signature to update an
   existing installation. A development build can have a different signature.

A private repository, a project with no releases, or a release missing the Android
APK may show **No public Android release is available yet**. Check your connection
if GitHub cannot be reached. The app accepts only this project's named Android
asset. It does not run an installer or verify a separate update-service signature.

## Optional automatic startup

Only enable a host at login if you intend to make its desktop available to paired
devices whenever you sign in. The installers below rewrite `device.toml` and replace
the previously selected startup roles. Back up any custom settings first.

### Linux with systemd

From an extracted release or a local release build, install the launcher first. Choose
the login command for your device.

```sh
scripts/linux/install-launcher.sh
scripts/linux/install-autostart.sh --station --app               # View another computer
scripts/linux/install-autostart.sh --host --output DP-1 --app    # Share a specific output
```

Replace `DP-1` with your display's name. You can also combine `--host --output DP-1`
and `--station`. To remove startup entries, run `scripts/linux/uninstall-autostart.sh`.

### macOS

The [LaunchAgent scripts](../scripts/macos/README.md) use the app installed at
`~/ecran-comun/Ecran comun.app`. Run `scripts/macos/install-autostart.sh --app` from
a source checkout to start the host and menu at login. To remove the login entries,
run `scripts/macos/uninstall-autostart.sh`.

### Configuration

Linux uses `$XDG_CONFIG_HOME/ecran-comun/device.toml`, normally
`~/.config/ecran-comun/device.toml`. macOS uses
`~/Library/Application Support/ecran-comun/device.toml`.

```toml
[autostart]
host = ["--output", "DP-1"]   # Linux host arguments
station = true
```

The menu also uses these arguments when starting the host. A missing or false entry
disables that role for `autostart-run`. The login supervisor can restart a crashed
role. Quitting normally leaves it stopped until the next login.

## Release machine

If `ecran-comun update status` mentions a missing release key, the public build is
working as intended. It has no automatic update service. Follow the [manual update
steps](#manual-updates) above. You do not need to configure a server or generate a key.

The [desktop packaging workflow](../.github/workflows/release.yml) runs manually on a
tag and produces archives for review. Android CI checks both the debug and unsigned
release builds. The maintainer signs the release APK locally and publishes it with
`SHA256SUMS` on GitHub Releases.
