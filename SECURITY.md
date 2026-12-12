# Security and privacy

## Report a vulnerability

Use [GitHub private vulnerability reporting](https://github.com/Fushi500/ecran-comun-app/security/advisories/new).
Include the affected release, platforms, the impact and steps to reproduce it. Keep
sensitive details out of public issues. Redact device names, network addresses, PINs,
QR codes, screen contents and clipboard data. Never attach a configuration directory
or a private key.

## What pairing allows

- Use Ecran comun on a trusted private network or Tailscale. The default host port is
  UDP 47900. Do not expose it through port forwarding. The transport checks peer
  addresses during pairing and normal connections.
- **Pair device** opens a 90-second window. A six-digit PIN is used for a SPAKE2
  exchange. The window allows up to five attempts and closes after success. Anyone
  who sees the QR code or PIN and can reach your host could try to pair.
- Paired peers reconnect with mutually authenticated TLS 1.3 and pinned certificates.
  A paired device may see screen contents, hear audio and send keyboard and pointer
  input. Clipboard sharing can transfer text, images and copied files. A separate
  second-screen identity can also receive clipboard content.
- Desktop pairing uses the same trust store for the host and viewer. A computer you
  pair to view can also connect to your host when you share. Removing its viewer
  shortcut or stopping the viewer does not revoke that access. Check **Paired
  devices** on the sharing computer, including disconnected devices.
- To disable incoming input, start the host with `--view-only`. To disable clipboard
  sharing, add `--no-clipboard`. These settings are independent.
- Stop sharing when you are finished. If a device is lost or no longer trusted, use
  **Revoke** on the host for every identity belonging to that device. Revocation
  removes the pairing and disconnects the peer.
- The local host control socket is restricted to the user running the host. Protect
  that user account and its configuration files. The app collects no telemetry.

The public Android app contacts GitHub when you explicitly check for an update.
Android handles a download only after you confirm it. Freezing the picture
holds a frame in memory and pauses local input. The host can still be streaming.

For upgrades, follow the [manual update instructions](docs/updates.md).
