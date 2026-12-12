# Install Ecran comun on Linux

The first release provides [Linux build instructions](../CONTRIBUTING.md#linux).
The following steps apply to packaged desktop builds when available.

Use the **x86_64** archive in a **Wayland** session with **glibc 2.35 or
newer**. The package includes FFmpeg and SDL 3. Your system provides WebKitGTK
4.1, GTK 3, libsoup 3, VA-API, DRM, GBM, XKB and PulseAudio support.

- **Viewing or extending** needs a VA-API driver with HEVC decoding.
- **Sharing** needs HEVC encoding and a compositor with wlroots screencopy
  v3. Remote input also requires virtual keyboard and pointer support. A
  Linux host needs Hyprland to create extra displays.
- **Host audio** uses PulseAudio or PipeWire's PulseAudio server. Install
  `pactl` for speaker routing. If routing fails, sound can keep playing on
  the host while you listen remotely.

## Check the download

Download `ecran-comun-linux-x86_64.tar.gz` and `SHA256SUMS` from the same
[release](https://github.com/Fushi500/ecran-comun-app/releases). Run this command
in the download directory and continue only if the archive reports `OK`.

```sh
grep '  ecran-comun-linux-x86_64\.tar\.gz$' SHA256SUMS | sha256sum --check
```

Extract the entire archive and keep the two programs beside the `lib/` folder.
If you already extracted it, run the last command inside the extracted folder.

```sh
tar -xzf ecran-comun-linux-x86_64.tar.gz
cd ecran-comun-linux-x86_64
scripts/linux/install-launcher.sh --check
```

The check loads both programs without opening a window, connecting or installing.
It does not test your GPU or desktop session. If the loader names a missing
library, use your distribution's package manager to find the runtime package
that provides it, then repeat the check.

| Library in the error | What to check |
| --- | --- |
| `libwebkit2gtk-4.1.so.0`, `libjavascriptcoregtk-4.1.so.0` | WebKitGTK 4.1 and JavaScriptCore 4.1 |
| `libgtk-3.so.0`, `libsoup-3.0.so.0` | GTK 3 and libsoup 3 |
| `libva.so.2`, `libva-drm.so.2`, `libgbm.so.1` | VA-API, its DRM backend and GBM |
| `libpulse.so.0`, `libxkbcommon.so.0` | PulseAudio client library and libxkbcommon |
| `libSDL3.so.0`, `libavcodec.so.63`, `libavfilter.so.12`, `libavutil.so.61` | Extract the archive again with its bundled libraries |

## Open or install

To try the app from this folder, run `./ecran-comun-app`. To add **Ecran comun**
to your application menu, run the installer as your regular user.

```sh
scripts/linux/install-launcher.sh
```

The installer checks both programs again, copies them and their libraries into
`~/.local/lib/ecran-comun`, and replaces the `ecran-comun` and `ecran-comun-app`
commands in `~/.local/bin`. It leaves login settings and saved pairings alone.
Open **Ecran comun** from the menu or run `~/.local/bin/ecran-comun-app`.

On the host, open **Share my screen**, choose a display, then select **Start
sharing → Pair device**. On the other device, choose **Pair a computer** and
enter the host address and PIN. Use **Stop sharing** on the host to end access.

For an upgrade, stop sharing, quit the viewer and menu, then repeat these
steps with the new archive.
