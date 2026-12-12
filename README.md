# Ecran comun

**Control your computer over a LAN or Tailscale, or turn a laptop or Android tablet into a second screen.**

Open the desktop you left running at home. At your desk, put chat and reference
material on a tablet and keep the main display for your work. Your devices connect
directly. Ecran comun needs no account or dedicated server and collects no telemetry.

![My desk with a main display, a laptop on the left and a tablet on the right](docs/images/desk.png)

[Download the Android APK](https://github.com/Fushi500/ecran-comun-app/releases/latest/download/ecran-comun-android.apk) · [Build for desktop](CONTRIBUTING.md#build-from-source) · [Set up a second screen](docs/setups.md) · [Security](SECURITY.md)

## Which devices work?

| Device | Share its desktop | View another computer | Use as an extra screen |
| --- | --- | --- | --- |
| Linux x86_64 | Compatible Wayland compositors | Yes | Yes |
| Apple Silicon Mac, macOS 14.2+ | Yes | Yes | Yes |
| Android 10+, ARM64 or x86_64 | No | Yes | Yes |

- **Linux** uses VA-API for HEVC video. The packaged viewer needs a Wayland
  session. Sharing requires the wlroots screencopy protocol and remote control
  needs virtual keyboard and pointer support. Creating an extra display on a
  Linux host requires Hyprland. GNOME, KDE and X11 hosts are unsupported.
- **macOS** uses ScreenCaptureKit, VideoToolbox and Metal. Check Screen Recording,
  Accessibility and System Audio in **Share my screen**.
- **Android** needs an HEVC decoder. Keep the app open while using it as a display.

There are no Windows or iOS clients.

## Connect for the first time

Start with a [Linux](CONTRIBUTING.md#linux) or [Mac](CONTRIBUTING.md#macos)
host built from source. Open `ecran-comun-app` on Linux or `Ecran comun.app`
on macOS. For a phone or tablet, download the signed APK and
[check its signature](docs/updates.md#android-downloads). The first release
includes the Android app and source code for all three platforms.

1. **On the computer you want to reach**, open **Share my screen**. On Linux,
   choose a display. Select **Start sharing**, then **Pair device**.
2. **On a laptop or desktop**, choose **Pair a computer**. Enter the address and
   six-digit PIN shown on the first computer. **On Android**, choose **Pair a computer**
   and scan the QR code or enter the address and PIN. The code expires after 90 seconds.
3. **Choose what to do** with the paired computer.

| I want to… | On a laptop or desktop | On Android |
| --- | --- | --- |
| Control the existing desktop | Select the computer by name | Tap **Open** |
| Drag windows onto an extra display | Open the computer’s **⋯** menu and choose **Use as second screen** | Tap **Extend** |
| Mirror an already open desktop | Choose **Mirror** for that extra display | Tap **Mirror** |
| Change which screen goes where | Drag an extension or choose **Arrange pair** | Choose **⋯** and extend left or right |

A laptop acting as an extra display uses a separate identity. The first time,
choose **Pair screen**, get a fresh PIN from **Pair device**, and select **Extend**
when pairing finishes. Android reuses its pairing.

Use a LAN address on the same network. For access away from home, connect both
devices to Tailscale and pair with the host's Tailscale address. The default port
is **UDP 47900**. Keep it private. There is no need to forward a router port.
If you can’t reach a Mac, [check the address and Mac network permissions](scripts/macos/README.md#connection-checks)
before requesting another PIN.

<p>
  <img src="docs/images/host-panel.png" width="70%" alt="Sharing controls, addresses and paired devices">
  <img src="docs/images/android-home.png" width="24%" alt="Android with Open, Mirror and Extend actions for each computer">
</p>

*Screenshots use example devices and addresses.*

## While connected

**My desk** can hold eight other computers alongside your own. Press the
shortcut next to a name to open it. With the default bindings, `Ctrl+Alt+1`
and `Ctrl+Alt+2` switch slots. The shortcuts also work in the focused
**Open a computer** window before the viewer starts. Check **This computer**
for your return shortcut, or open **Quick menu** and choose **Return to desktop**.

**Arrange pair** puts one extension on either side of the main screen. Drag a
window across the matching edge. Pin a display to keep it on one computer when
you switch, or use **Follow all** to bring the active screens with you.
[Set up a laptop and tablet together](docs/setups.md#three-screens-two-computers).

On Android, **Open** visits a PC without replacing your saved display layout.
**Freeze picture** holds a frame locally until you tap **Resume**.
To download a newer APK, open **Updates** and choose **Check for updates**.
[How manual downloads work](docs/updates.md#android-downloads).

**Stop viewer** disconnects your viewing session. To end access to your computer,
use **Share my screen → Stop sharing**. Sharing can continue after you close the
window. Desktop pairing establishes trust in both directions. A trusted device can
connect when you share, including after a restart. Use **Revoke** for each identity
you no longer trust. See [what pairing allows](SECURITY.md#what-pairing-allows).

## Under the hood

Ecran comun streams HEVC video and Opus audio over QUIC. Reed–Solomon error
correction can recover lost video packets. Pairing uses SPAKE2, then peers
reconnect with pinned TLS certificates. For protocol details, see the
[wire format and session flow](docs/protocol.md).

- [Layouts, keyboard controls, command-line options and troubleshooting](docs/setups.md)
- [Manual updates and optional startup at login](docs/updates.md)
- [Measuring picture quality and frame delivery](docs/testing.md)
- [Building, testing and contributing](CONTRIBUTING.md)

Licensed under [GPL-3.0-only](LICENSE). See [NOTICE](NOTICE) for upstream projects,
fonts and third-party credits.
