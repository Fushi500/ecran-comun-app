# Using more than one screen

A **host** runs the apps. A **station** is the computer whose keyboard, mouse and
screen you use. A second screen can mirror the host or extend its desktop.

## Pair computers

1. On the host, open **Share my screen**, start sharing and choose **Pair device**.
2. On the computer you sit at, choose **Pair a computer**. Enter the host's address
   and six-digit PIN. On Android you can instead scan the QR code.
3. Select the paired computer to see its desktop. The shortcut under **This
   computer** brings you back. You can also choose **Return to desktop** from
   the **Quick menu**.

The desktop has nine numbered slots. One belongs to this computer and the
other eight are for remote PCs. Existing slot numbers stay the same. Custom
shortcuts take priority. If another slot already uses a new computer's
shortcut, select the computer by name.

With the viewer stopped, focus **Open a computer** and press a saved shortcut.
During startup you can change your mind by pressing a different shortcut or
the local one. Once the viewer is running it handles switching. The default
Quick menu shortcut is `Ctrl+Alt+0` where supported.

Both devices need a route to the selected address. On the same private network, use
the LAN address. Away from home, connect both devices to Tailscale and use the host's
Tailscale address. The default port is UDP 47900. Do not forward it on your router.

## Add a second display

### A laptop or another desktop

1. On the device that will become the extra display, use **Pair a computer** first.
2. Open the paired computer's menu and select **Use as second screen**.
3. On the first connection, select **Pair screen**. On the host, choose **Pair device**
   again. Enter the fresh PIN on the second screen. The desktop viewer and its extra
   display have separate identities.
4. Choose **Extend** when the PIN is accepted. For later sessions, use **Use as
   second screen** and then **Extend**. Repeat this setup on each computer you
   want the laptop to follow.

### An Android tablet or phone

Pair once with each computer. Keep Ecran comun in front while using it as a
display. The computer list offers three actions.

- **Open** opens the remote desktop. When a main station already has the same
   desktop open, the app may join it as a mirror. A visit leaves your saved
   screen position and source intact. Tap **Open saved layout** to return.
- **Mirror** shows a copy without taking control or sharing the clipboard.
  It needs another viewer to have the desktop open. If you see **Waiting for
  the main screen**, open it on that viewer or go back and choose **Open**.
- **Extend** opens an extra display using the current position. To save a side
  and a source, choose **⋯ → Extend on the left** or **Extend on the right**.

![Android tablet with sample computers and separate Open, Mirror and Extend controls](images/android-tablet.png)

Tap **Freeze picture** in the viewer bar to hold a still on this device. Remote
input and clipboard sync pause. Audio continues if enabled. Video still streams
underneath, so **Resume** returns to the current frame. Switching sessions or
leaving the viewer discards the still. This is a viewing aid, not a way to stop
sharing or save a screenshot.

## Three screens, two computers

Suppose you control two computers from one keyboard. You want your laptop on the
left and your Android tablet on the right.

1. Pair the main viewer, laptop and tablet with each computer they will show.
   Use the laptop’s second-screen PIN for each host as described above.
2. Select the first computer on your main viewer. Open **Extend** locally on the
   laptop and keep Ecran comun open on the tablet. A remote layout cannot start
   a viewer on an idle laptop.
3. On the main viewer, open **My desk → Arrange pair**. Select the laptop on
   the left and the tablet on the right. **Apply layout** extends both displays
   and sets both to **Follow**. It leaves other displays alone.
4. Drag a window across the left or right edge. To reverse the arrangement,
   drag an extension across the main screen in **My desk**. Keyboard users can
   focus the display and press an arrow key, or use its display options.
5. Pin the tablet with the pin button. Switch to the other computer using its
   shortcut. The laptop follows while the tablet stays on the first computer.
   Windows can cross between displays of the same computer. They cannot cross
   between two different computers.
6. Choose **Follow all** to put the active extensions and mirrors back together.
   **Pin all** keeps them on the current paired computer. Neither action wakes
   inactive displays or changes a standalone full-screen session.

Use **Off**, **Mirror** and **Extend** independently on each screen. A mirror
needs a viewer of the main desktop and may pause when the last one switches
away. A pinned extension has its own video stream. A laptop redirected to
another computer by a layout receives video only. Use its local controls to
start a new interactive session.

The diagram shows the requested layout. For each host, the operating system
controls the actual output positions. A virtual display exists only while it is
in use. Move important windows back before disconnecting. Extending a Linux
host requires Hyprland.

## If something goes wrong

- **No connection.** Verify that sharing is running, both devices can reach the same
  private network, and the address and port match the host. A LAN address generally
  stops working when you leave that LAN.
- **Pair again.** Open the computer’s **⋯ → Connection details** and select
  **Pair again**. Check the address with the host and enter a fresh PIN.
  When all eight remote slots are occupied, use a saved address.
- **PIN rejected.** Open a fresh pairing window. Desktop second screens use a
  separate PIN. Keep PINs and QR codes private.
- **Linux capture or decode fails.** Check the selected Wayland output and verify
  that the GPU driver supports HEVC in the required direction. The host needs
  encoding and the viewing device needs decoding.
- **Video lags on a slower connection.** Start with one screen. On a Linux station,
  try a lower resolution or bitrate in the tray before turning more screens on.
  Reducing bitrate can trade fine detail for smoother motion.
- **Wrong screen after a switch.** Check whether that display follows the primary
  computer or stays on a particular host.

For automatic startup and manual upgrades, see [Start at login and updates](updates.md).

## Command-line controls

On Linux, `ecran-comun outputs` lists the available Wayland displays. To share
one display without allowing remote input or clipboard transfers, use its output
name in place of `DP-1`. Run this command in the active desktop session.

```sh
ecran-comun host --output DP-1 --view-only --no-clipboard --pair 90
```

For regular control, omit `--view-only`. The app and command-line host use the same
state by default. Stop an existing host before starting another. On macOS, use the
[app bundle](../scripts/macos/README.md) so screen recording and input permissions
belong to the app.

The desktop pairing dialog saves a computer in a numbered station slot. To run a
station in the foreground without the app, use `ecran-comun station`. If a station
is already running, use these commands from another terminal on the same device.
Replace `2` with the desired host slot.

```sh
ecran-comun control '{"cmd":"state"}'   # Inspect local_slot, hosts and arrangement
ecran-comun station switch 2           # Show the main display
ecran-comun station extend 2           # Use the paired second-screen identity
ecran-comun station stop               # Disconnect and return to the local desktop
ecran-comun station start              # Resume the running station
ecran-comun station quit               # Exit the station process
```

The state response contains machine names, addresses and fingerprints. Keep it
private. The separate `ecran-comun pair` command stores a peer for tools such as
`dev test-client`. Use the desktop pairing dialog to create a station slot.
