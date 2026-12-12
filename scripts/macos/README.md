# Ecran comun on macOS

Use an Apple Silicon Mac with macOS 14.2 or newer. To build a local app, install the
Xcode command line tools, rustup and Homebrew, then run these commands from the repository root.

```sh
brew install opus
EC_SIGN=adhoc scripts/macos/build-bundle.sh --out bundle
open "bundle/Ecran comun.app"
```

The development build uses an ad hoc signature. It is not notarized. macOS may ask you to
grant access again after rebuilding. For tests and command-line builds, first run
`. scripts/macos/env.sh` in the same shell to link Homebrew's static Opus library.

## Sharing your screen

Open the app through Finder before granting permissions. Launching the command-line
program from Terminal can associate those permissions with Terminal. The sharing panel
links to the Screen Recording, Accessibility and System Audio settings. Allow incoming
connections if the firewall asks. Use the same app path after granting permissions.

## Connection checks

1. On the Mac, open **Share my screen** and check that sharing is running. Use the
   address and port shown there. For Tailscale, choose the Tailscale address and
   check that both devices are online. The default sharing port is UDP 47900.
2. If the connection times out, check **System Settings → Network → Firewall →
   Options** for incoming connections to this copy of Ecran comun. An ad hoc
   rebuild can be treated as a different app. Leave the firewall enabled.
3. For a direct LAN connection on macOS 15 or later, also check **Privacy & Security
   → Local Network**. A successful test over SSH does not establish that the app
   has LAN access when opened from Finder.
4. If the connection opens but the picture is missing, check Screen Recording
   permission for the app. If pairing has expired, choose **Pair device** again.

## Running at login

The optional LaunchAgent scripts use `~/ecran-comun/Ecran comun.app`. To build there, omit
`--out bundle`. For an existing installation, place the app there first and open it once.
Grant access before turning on automatic sharing.

```sh
scripts/macos/run-host.sh --pair 90       # Start once and allow pairing for 90 seconds
scripts/macos/stop-host.sh               # Stop the host
scripts/macos/install-autostart.sh --app # Start the host and menu at the next login
scripts/macos/uninstall-autostart.sh     # Remove the login items
```

Installing autostart replaces `device.toml` in `~/Library/Application Support/ecran-comun/`.
Save custom settings before running the installer. With autostart installed, `run-host.sh`
starts the configured host and ignores additional host arguments.
Logs are under `~/ecran-comun/logs/`. Keep logs and pairing information private.
