# ecran-comun protocol (version 0.4)

The protocol between hosts and clients (stations and extenders). It is our own
protocol, not GameStream/Moonlight compatible. It is designed for N devices and
N displays from the start, so phones, tablets and other screens can join
later without a rewrite.

Code: `crates/ec-proto` (pure encoder/decoder, no I/O) and `crates/ec-core`
(QUIC sessions, pairing, transfers).

## 1. Terms

| Term | Meaning |
| --- | --- |
| Device | One machine or app running `ecran-comun`, with its own key pair. |
| Host | Device whose apps run. Owns displays, captures and encodes them, injects input. |
| Client | Station or extender. Connects to hosts, shows displays, sends input. |
| Station | Client where the user sits. Holds one connection per host and makes one host *active*. |
| Extender | Client that shows one extra display of the host (laptop now; phones and tablets later). |
| Display | One screen of a host, real or virtual, with a `display_id` (u8) unique per host. |

## 2. Transport

- QUIC (RFC 9000) through `quinn`, TLS 1.3 only, ALPN `ecran-comun/<major>`.
- Only over private networks. Clients connect to, and hosts accept connections from, only
  private addresses: Tailscale (100.64.0.0/10, fd7a:115c:a1e0::/48), a private LAN
  (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, fc00::/7, fe80::/10) or loopback. A host
  binds `0.0.0.0:47900` by default (or `--bind`) and refuses any connection from another
  source, the public internet above all, during a pairing window too. Nothing is
  port-forwarded; device keys and pinned certificates are the inner wall.
- The client opens the connection. A station opens one connection per host
  and keeps all of them up after Start, which makes switching hosts a
  control message rather than a new handshake.
- MTU: Tailscale's MTU is 1280. QUIC runs with `initial_mtu = 1200` and MTU
  discovery off, so no packet ever exceeds what the tunnel carries (on
  loopback too, so tests cannot pass with oversize packets). Media datagrams
  are at most `MAX_DATAGRAM = 1100` bytes including our header.
- Keep-alive 500 ms, idle timeout 5 s: a silent network drop is noticed
  within about 5 s on both sides.

### Channels

| Channel | QUIC primitive | Direction | Priority | Reliability |
| --- | --- | --- | --- | --- |
| Control | first bidirectional stream, opened by the client | both | 50 | reliable, ordered |
| Input | one unidirectional stream per connection | client to host | 100 (highest) | reliable, ordered |
| Video | datagrams, kind 1, `stream = display_id` | host to client | n/a | loss-tolerant, FEC |
| Audio | datagrams, kind 2 | host to active station | n/a | loss-tolerant |
| Microphone | datagrams, kind 3 | client to host | n/a | loss-tolerant |
| Camera | datagrams, kind 4, `stream = camera_id`; `CameraStart` and `CameraStop` on the control stream | client to host | n/a | loss-tolerant, FEC |
| Clipboard text | control stream (`ClipboardText`) | both | 50 | reliable |
| Clipboard files and images | one bidirectional stream per transfer | both | -100 (lowest) | reliable |
| Host switching | control stream (`Activate`, `Deactivate`) | station to host | 50 | reliable |

Input is reliable on purpose: a lost key-up leaves a key stuck on the host.
On a LAN the cost of retransmission is one round trip (~1 ms over Tailscale).
Stream priorities make sure input and control are never queued behind file
data (measured below).

A client drops input while it is disconnected (stale input is worse than
none), so a key-up can still be lost across a drop. When a session ends or a
new connection replaces it, the host injects a release through its input sink
for every key and mouse button the old session still holds.

## 3. Message framing and versioning

Reliable streams carry framed messages:

```
type_id: u16 BE | len: u32 BE | payload[len]     (len <= 1 MiB)
```

Payloads are `postcard`-encoded structs (`ec-proto/src/msg.rs`). Rules:

1. **New message**: gets a new `type_id`. A receiver that does not know a
   `type_id` skips the frame (the length makes that possible) and keeps going.
   Retired ids are never reused.
2. **New field**: only appended at the end of a struct. Older receivers ignore
   the trailing bytes (tested: `appended_field_is_ignored_by_older_decoder`).
   A sender fills an appended field only when the peer's `Hello.proto_minor`
   says it knows the field, because a newer decoder cannot read an older,
   shorter struct.
3. **Anything else** (reordering, removing, changing a type) is a new major
   version: new ALPN, and peers with different majors refuse each other with
   an `Error` message.
4. A known `type_id` with a malformed payload is answered with
   `Error { code: BadMessage }` and the stream continues.
5. Enums inside a payload (input kinds, codecs) cannot grow compatibly; a new
   variant is a new message type or a minor version gated by `Hello`.

Bulk data never goes through framed messages; transfers stream raw bytes
after a header (section 9).

| Type ids | Group |
| --- | --- |
| 1-31 | session and control (`Hello`, `Capabilities`, `Subscribe`, `SubscribeResult`, `VideoLimits`, `Unsubscribe`, `Activate`, `Deactivate`, `KeyframeRequest`, `Ping`, `Pong`, `ClipboardText`, `Error`, `ClipboardFiles`, `ClipboardFetch`, `CursorMode`, `CursorShape`, `CursorState`, `CameraStart`, `CameraStop`, `Setup`, `DeviceInfo`, `Devices`, `DisplaySide`) |
| 16-18 | cursor: `CursorMode` (16), `CursorShape` (17), `CursorState` (18) |
| 19-20 | client camera: `CameraStart` (19), `CameraStop` (20) |
| 21-24 | setups: `Setup` (21), `DeviceInfo` (22), `Devices` (23), `DisplaySide` (24); see `docs/setups.md` |
| 32-47 | input (`Input`) |
| 48-63 | transfers (`TransferOffer`, `TransferReply`) |
| 64-79 | pairing (`PairStart`, `PairReply`, `PairConfirm`, `PairResult`) |

## 4. Device identity and pairing

**Identity.** Each device generates a long-lived self-signed certificate
(ECDSA P-256, `rcgen`) on first start. Its SHA-256 fingerprint (over the DER
certificate) is the device id. The private key never leaves the device (on
Unix it is stored with mode 0600).

**Pinning.** There is no CA. Both sides present their certificate (TLS
mutual authentication, client auth is mandatory) and accept the peer only if
its fingerprint is in their trust store:

- a client pins the exact fingerprint of the host it connects to;
- a host accepts any fingerprint in its trust store.

The TLS 1.3 handshake signature is always checked against the presented
certificate's key, so copying a device's public certificate is not enough
(tested: `unknown_or_impostor_devices_are_refused_at_handshake`). In TLS 1.3
the client finishes before the server checks the client certificate, so a
refused client may see the handshake complete and then be closed at once;
the host never starts a session for it.

**Pairing a new device** (`ec-core/src/pairing.rs`):

1. On the host the user opens a pairing window (menu item later). The host
   shows a 6-digit PIN from the OS CSPRNG. The window lasts until a pairing
   succeeds, the time runs out, or `MAX_ATTEMPTS = 5` attempts are used.
2. While the window is open, the host's TLS verifier lets unknown devices
   finish the handshake, but such a connection can only run pairing.
3. The new device connects without pinning the host yet and runs SPAKE2
   (Ed25519 group, RustCrypto `spake2`) with the PIN as password and both
   fingerprints as identities:
   - client -> `PairStart { client_name, spake_a }`
   - host -> `PairReply { host_name, spake_b, confirm_host }`
   - client checks `confirm_host`, then -> `PairConfirm { confirm_client }`
   - host checks it, adds the client to its trust store, -> `PairResult { ok, host_fingerprint }`;
     the client adds the host to its trust store.
4. `confirm_x = HMAC-SHA256(K, role || exporter)` where `K` is the SPAKE2 key
   and `exporter` is the TLS exporter of this connection (label
   `EXPORTER-ecran-comun-pairing`, context `client_fp || host_fp`). A
   machine-in-the-middle terminating TLS on both sides has two different
   exporters and fails, even if it relays the SPAKE2 messages.
5. The host charges an attempt when `PairStart` arrives, before it sends
   anything derived from the PIN, so disconnecting early does not avoid the
   limit. SPAKE2 gives an active attacker one PIN guess per attempt and a
   passive one none; 5 guesses out of 10^6 PINs is a 0.0005% chance.
6. Pairing then closes the connection; the device reconnects normally, now pinned.
7. If the connection drops after the host stored the device but before the
   device got `PairResult`, the device can pair again: the host accepts
   `PairStart` from an already trusted device too, under the same window,
   PIN and attempt rules.

A device is removed by deleting it from the trust store (UI later).

## 5. Session setup and capability announcement

After the handshake the client opens the control stream and sends `Hello`;
the host answers `Hello` and `Capabilities`:

```
Hello { proto_major, proto_minor, role, device_name, software }
Capabilities {
  displays: [DisplayInfo { id, name, width, height, refresh_hz, is_virtual }],
  video_codecs: [H264 | Hevc | Av1 | Synthetic],
  audio_codecs: [Opus | Synthetic],
  input_kinds: bit set (keyboard, mouse, scroll, text, touch, pen),
  audio_out, microphone: bool,
  clipboard: { text, image, files, max_file_bytes },
  camera_input: bool,                      // appended at minor 3
}
```

`camera_input` says the host takes a camera from clients (section 7, "Client camera
and microphone"). It is the last field, appended at minor 3 (`CAMERA_INPUT_MINOR`). A
host sends `false` to a client whose `Hello.proto_minor` is below 3, and a client
reads the field only from a host at minor 3 or higher; the decoder also reads a
shorter, older `Capabilities` as `camera_input = false`.

The host advertises the video and audio codecs provided by its media backend.

**Extender screens (macOS host).** The Mac lists displays 16 and 17, "Extender 1 (virtual)"
and "Extender 2 (virtual)", `is_virtual: true`, each with a nominal 1920x1080 (the same
ids a Linux host uses). The ids are fixed, so a monitor plugged in later does not move
them (real displays take 0..16). Nothing exists until a client subscribes to one of them:
the host then makes a virtual display at the size of that client's `VideoLimits` (its
screen), captures it, and removes it when the stream ends (unsubscribe or disconnect).
Each display has its own name and serial number, so macOS treats the two as two monitors.
It is placed on the side its client asked for with `DisplaySide` (right when it did not
say), beyond the main display and any display already on that side, without moving the
main display (the host checks the main display's origin and mode after
creating one, and tears the new one down and refuses the subscription if they changed).
The two ids are independent: one can come and go, or reconnect, while the other streams;
a reconnect of the same id waits until its old stream is fully gone. macOS drops such a
display only when the process that made it exits, so the host keeps each one in a helper
process (`ecran-comun dev virtual-display`) and ends it. An extender connects with role
`Extender` and never sends `Activate`/`Deactivate`: its stream stays watched, and the
station keeps the host's audio and the active state. Relative pointer moves from the
station may cross between the main display and the extender screens (any active display).
A button pressed through one display is released through it, even when the pointer has
moved to another, and when an extender screen goes away what its input still holds is
released.

Planned, not implemented yet: a client sends its own `Capabilities` (decoders, screen
size, input devices). Today the extender's screen size comes from its `VideoLimits`.

**Android extender.** The Android app (mode 3, "Extend") connects with role `Extender`,
no audio and no `Activate`, and subscribes to the first `is_virtual` display of the
probe; when one is refused as streamed to another device it tries the next. Because the
Mac makes the virtual display at 1x, the app does not ask for its own pixels (text would
be tiny on a 2560x1600 tablet) but for its screen divided by a factor, aspect kept, sides
even and within 640..8192: Comfortable 1.6 (the default, 1600x1000 on that tablet),
Large 2 (1280x800), Native 1 (2560x1600), saved per host. The decoder scales the picture
up to the screen. The virtual display's size is fixed when it is made, so the app locks
its orientation for the session; "Rotate the extra screen" reconnects with width and
height swapped, and while the host refuses with "the previous extender screen is still
being removed" (or "display is still starting") the app asks again every second for up
to 10 s. Planned, not implemented: a Retina (2x backing) request, so a client could get
sharp text at a larger UI size.

**Mirror and Extend.** Each host row on the Android hosts screen has two buttons.
"Mirror" shows the host's real screen (mode 1; with several real screens the app asks
which). "Extend" is the extender above. Extend is the default for a host with no choice
yet. The last choice is remembered per host (in the app's own preferences, keyed by the
host fingerprint, not in `hosts.json`), is highlighted, and is what a tap on the row
starts. The viewer's More menu has "Switch to Mirror" or "Switch to Extend", which stops
the session, starts the other mode on the same host and remembers it. If Extend is chosen
by hand and the host lists no virtual display, the app opens Mirror and says so in one
line; the saved choice stays Extend. A choice that came from a host's instruction never
falls back: with no virtual display the app shows one line and opens nothing. The
decision is `ModeChoice` (origin manual or remote, the probed displays).

## 6. Sessions: one host, many clients, many displays

- `Subscribe { display_id, codec, max_fps, fec_percent, mirror }` asks for one
  display; `max_fps` is capped by the display's refresh rate and at 60 on
  links above 8 ms RTT. The host answers `SubscribeResult::Ok` or `Refused { reason }`.
  It refuses codecs its media backend does not provide and reports any
  backend error starting video.
  A client may subscribe to several displays (an extender with two screens,
  a phone showing a second display later).
  `mirror` is appended at minor 4 (`SETUP_MINOR`): a client sends a mirror
  subscription only to a host at minor 4 or higher, and a host reads a shorter,
  older `Subscribe` (or one from a client below minor 4) as `mirror = false`.
- `VideoLimits { display_id, max_width, max_height, max_kbps }` (type 13) comes before
  `Subscribe` and asks for at most that picture size (scaled to fit, aspect kept) and
  bitrate; 0 means no limit. The host keeps the latest one per display for the
  connection and hands it to the backend when the display's stream starts; a stream
  already running keeps its size until it is subscribed again. A host that does not
  know type 13 skips it and streams at the display's size (tested:
  `platform_backend_advertises_codecs_and_delivers_encoded_payloads`).
- `CursorMode { display_id, client_side }` (type 16) comes before `Subscribe`, next to
  `VideoLimits`, and says who draws the mouse cursor of that display. The host keeps the
  latest one per display for the connection, and a client sends it again before every
  subscription (also after a reconnect or a resubscribe). With `client_side` set, a host
  that knows the message and can read its cursor leaves the cursor out of that display's
  video and sends `CursorShape` and `CursorState` on the control stream; a stream already
  running keeps its mode until it is subscribed again. A host that does not know type 16
  skips it and keeps drawing the cursor into the video, and then sends no cursor messages.
- `DisplaySide { display_id, side }` (type 24, `side` is right or left) comes before
  `Subscribe`, next to `VideoLimits`, and says on which side of the host's main display an
  extender screen goes. The host keeps the latest one per display for the connection and
  hands it to the backend when it makes the display; a display that exists keeps its place
  until it is subscribed again. A host that does not know type 24 skips it and makes the
  display on the right.
- `CursorShape { id, width, height, hot_x, hot_y, rgba }` (type 17), host to station, once
  per new shape; the station keeps shapes by `id`. `rgba` is straight (not premultiplied)
  RGBA8, row-major, `width * height * 4` bytes, 1 to 256 pixels per side. A receiver
  refuses any other size (`Error { code: BadMessage }`, the stream continues), and a sender
  never produces one. The hot spot is the click point inside the image; a station clamps it.
- `CursorState { display_id, x, y, ref_width, ref_height, shape_id, visible }` (type 18),
  host to station: where the cursor is on one display, in the display scaled to
  `ref_width` x `ref_height` exactly like `Input::MousePosition`, which shape to draw and
  whether it is shown. The host sends it when anything changed, at most every 8 ms per
  display; while the control stream is busy only the newest state is kept (tested:
  `cursor_is_not_sent_while_paused_and_is_sent_again_on_activate`). A shape always goes
  out before the first state that names it. A state naming a shape the station does not
  have leaves the station's last shape in place.
  The host sends no cursor message to a paused (unwatched) session. `Activate` makes it
  send the current shape and state again, since the station may have dropped them.
  A media backend that does not read the cursor keeps drawing it into the video and
  the station gets no cursor messages (tested:
  `client_cursor_gets_one_shape_then_states_and_a_station_that_does_not_ask_gets_none`).
- `Setup { issued_ms, nonce, label, assignments }` (type 21, minor 4, `SETUP_MINOR`) is
  what one device tells the others to do (show a host, extend it, or show its own
  desktop). A client sends it only to a host at minor 4 or higher. The decoder checks the
  size and name limits (at most 8 assignments, read without allocating for a larger
  count), so a malformed one is a decode error: the host answers `Error { code: BadMessage }`
  and does not forward it (tested: `a_setup_reaches_the_other_clients_and_the_host_event_but_not_the_sender`,
  `a_crafted_assignment_count_is_refused_without_a_large_allocation`). The host forwards a
  valid one, unchanged, on the control stream of every other session at minor 4 or higher,
  at most one per 250 ms per sending session: one that comes sooner waits, a newer one
  from the same session replaces it, and the newest goes out when the interval ends
  (tested: `setups_sent_too_soon_wait_and_the_newest_goes_out`), and keeps nothing: a session below minor 4 gets none, and one that connects later gets
  none (tested: `a_setup_goes_only_to_sessions_at_the_setup_minor_that_are_connected_now`).
  The fields, the limits and what a receiver does are in `docs/setups.md`.
- `DeviceInfo { name, os, product, caps, sure }` (type 22, client to host) is sent right
  after `Hello` to a host at minor 4 or higher. The host answers every session at minor 4
  or higher with `Devices { devices }` (type 23, at most 32 entries, each a TLS fingerprint
  and a `DeviceInfo`; the host itself first when it has a description): on connect, on every
  `DeviceInfo` and on every disconnect or replace. Unknown `os` and `product` codes read as
  other and unknown. The decoder checks the name rule and the entry count (tested:
  `devices_lists_the_host_first_and_every_connected_client_and_tracks_disconnects`,
  `a_host_without_a_device_is_not_listed_and_a_minor_3_peer_gets_no_device_messages`).
- **Each display streams to at most one client at a time.** A second client
  asking for an owned display is refused (tested:
  `display_owned_by_one_client_is_refused_to_another`). The exception is a watched
  client (one that has not sent `Deactivate`) asking for a display whose owner is
  not watched: the host stops the owner's stream, tells it `Error { code: StreamEnded }`
  and streams the display to the new client. The host remembers every display a
  client asked for until it unsubscribes or disconnects, so `Activate` takes each
  one it does not own whose owner is unwatched, at once and without a new `Subscribe`;
  one that cannot be had is refused again (the same check as `Subscribe`, so a refusal
  that never changes is repeated too). A client that asked for displays and gets none
  is not activated: the active client, audio and clipboard stay where they are. A client
  sends a `Ping` before `Activate` and drops refusals that arrive before its `Pong`, which
  belong to earlier subscriptions. The owner keeps its other displays and its connection;
  a station that does not show the host does not subscribe again after `StreamEnded` (the
  host gives the display back on its `Activate`), and one that does is refused while the
  new owner is watched (tested:
  `the_station_that_shows_a_host_takes_its_display_from_an_unwatched_one_and_gives_it_back`,
  `a_watched_owner_keeps_its_display_and_the_second_station_is_refused`).
  A display may also have **mirror** subscribers (`Subscribe.mirror = true`, minor 4):
  they receive the same encoded frames as the owner without taking ownership, audio, or
  input, and stay attached while unowned; see `docs/setups.md` section 3.
- If the host's capture of a display ends on its own (the system stopped it), the host
  drops the assignment, releases what the client held on that display and sends
  `Error { code: StreamEnded }`. The client subscribes again with a backoff of 100 ms
  doubling to 2 s (tested: `host_tells_the_client_when_capture_ends_and_it_subscribes_again`).
- `Unsubscribe` releases every key and button the client holds on that display before
  the assignment goes (tested: `unsubscribe_releases_held_input`).
- The host starts encoding a display only while it is subscribed: after
  reboot a host waits without encoding, as the plan requires.
- Input carries the target `display_id`. The host accepts input only for
  displays assigned to the sending client; anything else is dropped and
  answered with `Error { code: NotSubscribed }` (tested:
  `two_clients_two_displays_and_input_routing`).
- **Active host and switching.** A station connects to every host after Start,
  and each connection subscribes to its display(s). `Activate` makes this
  host send audio to the station and makes it the station's clipboard target.
  `Deactivate` stops audio and pauses video after the unwatched grace period
  (currently zero). Subscriptions stay open. The host core drops video from
  paused streams, and backends can suspend capture and encoding. `Activate`
  requests a fresh keyframe and resumes video at that keyframe. A session
  that sends neither message starts with video enabled.
- **Reconnect.** A client reconnects with backoff (100 ms doubling to 2 s)
  and repeats its subscriptions and activation. When a device opens a new
  connection while the host still holds an old one (the client noticed a
  drop first), the new one replaces the old and takes over its displays
  (tested: `client_reconnects_after_host_drops_it`,
  `client_reconnects_after_network_drop`,
  `new_connection_from_same_device_takes_over`).

## 7. Media on datagrams

Every media datagram has a 28-byte header (big-endian), then one shard:

```
0  kind u8 (1 video, 2 audio, 3 microphone, 4 camera)
1  stream u8 (display_id for video, camera_id for camera)
2  flags u8 (0x01 keyframe)
3  header version u8 (0)
4  frame_index u32
8  frame_len u32
12 shard_index u16
14 data_shards u16
16 parity_shards u16
18 shard_len u16 (even, same for every shard of the frame)
20 pts_us u64 (sender clock when the frame was produced)
```

Ported from Sunshine (`src/stream.cpp`) and moonlight-common-c
(`src/RtpVideoQueue.c`, `src/VideoDepacketizer.c`), see `NOTICE`:

- A frame is split into `data_shards` equal shards (last one zero-padded);
  `parity_shards = ceil(data * fec_percent / 100)`, at least 2 for video,
  never more than `data_shards`.
- The receiver validates every header field (sizes consistent with
  `frame_len`, indexes in range, datagram length exact) before using it.
- Frames complete in order. When shards of frame N arrive, every frame older
  than `N - 3` that is still incomplete is declared lost (allows a little
  reordering, and detects loss even when nothing can complete).
- After a loss the receiver drops frames until a keyframe arrives, as
  Moonlight does.

**Keyframe requests.** The client sends `KeyframeRequest { display_id,
last_good_frame }` right away on the first loss after good frames, then again
after 100 ms, the gap doubling up to 1 s while frames are still lost or dropped
(the keyframe itself may be lost; a good frame resets the gap), and none when the same datagram already completed a keyframe.
The host signals its media backend to produce a keyframe. It ignores further
client requests until that keyframe has been queued to QUIC and the greater of
two RTTs and 100 ms has passed. `Activate` and `Host::request_keyframe` can
always request a keyframe.

**Congestion.** QUIC congestion control applies to datagrams. Both sides use
Cubic wrapped so that it only hears about loss above 10% of the bytes sent in
the last second or two, persistent congestion and ECN marks (`congestion.rs`):
Wi-Fi and phone links lose packets at random whatever the load, and plain
Cubic cut a 40 Mbit/s link with 0.5% loss to about 10. Real congestion is
handled by the video rate below and by the transfers' own pacing.

A frame is queued only if all of it fits in the datagram send queue, leaving
16 KiB for audio; otherwise the host skips the frame and requests a keyframe
from the backend. This keeps quinn from dropping the oldest queued datagrams,
which would usually be the tail of a large keyframe and stall recovery (found
by `video_survives_packet_loss_with_fec_and_keyframe_requests`). Inter frames
may fill the queue up to 100 ms of the current target (1 MiB at the backend
default, at least 24 KiB) beyond what is left of the last keyframe; one bigger
than that (a scroll) still goes in when nothing but a keyframe's tail is
queued. When the inter-frame budget is at most 64 KiB, inter frames can reuse
up to 64 KiB of space the keyframe has already vacated. This lets the opening
burst drain without a skip that would force another keyframe. The allowance
expires once a budget of inter frames has been sent and the queue falls to
half the normal budget. Another keyframe still has to wait for the queue to
fall within the normal budget. After 60
keyframes refused in a row (another display may hold the queue) one goes in
whenever it fits; a waiting keyframe does not count as a skip for the rate.

Above 8 ms RTT the video target starts at 10 Mbit/s. If that first RTT
would let QUIC send less than 8 Mbit/s in its initial 64 KiB window, the
host starts at one window per RTT with a 2 Mbit/s minimum. The client's
`max_kbps` cap always takes precedence. On a LAN the initial target is the
client's cap or the backend default. The encoder gets the wire target less
the parity. Every 250 ms the host checks the following signals.

- send-queue skips, more than half the parity (2% without) of at least 40
  packets lost, or a frame the parity could not repair: a 30% cut (45% at 20%
  loss or two skips), at most every 500 ms. quinn's congestion-event count is
  not used: it grows by one for every lost packet.
- queueing delay: the lowest smoothed RTT of the last second above the lowest
  of the last ten. A phone hotspot buffers seconds before it drops anything;
  jitter raises single samples, a standing queue all of them. 50 ms (or half
  the floor) cuts 15%, 200 ms (or the floor) cuts 40%, at most once per RTT
  and not while the RTT is falling from its peak since the last such cut.
  25 ms (or a quarter of the floor) only stops rises.

Cuts go down to 500 kbit/s, starting from 20 Mbit/s if the target was the
backend default. Two seconds after a cut, each clean second with video traffic
(an idle screen says nothing about the link; audio alone does not count)
raises a nonzero target by 12%. A high current RTT defers the increase until
a calmer sample arrives. A remote stream starting below 10 Mbit/s probes
with 25% increases while the smoothed loss is zero, all RTT samples are
within 12.5% of the floor, and no cut has occurred. The client's `max_kbps`
caps the target, including when it is below the floor.
With no cap, growth past 40 Mbit/s restores the backend default. Backends that
support live bitrate changes read the encoder rate from `StreamControl`. The
host logs link and stream counters every 10 seconds.

`cargo test --release -p ec-core --test bad_network -- --ignored --nocapture`
streams synthetic video through a shaped UDP link (rate, delay, jitter in
spells, random loss, a router queue) for a LAN, a long broadband path,
Wi-Fi, a phone hotspot and three worse links. The report includes frame
rate, gaps, transport latency, loss events, keyframes, audio and throughput.
`cold_ms` measures client launch to the first complete keyframe. `warm_ms`
measures reactivation of the same session to its first new keyframe. A dash
means the benchmark did not see a fresh keyframe in time. Neither measurement
includes decoding or rendering.

`EC_PROFILE` selects profiles by name, `EC_BENCH_SECS` sets the measurement
length after the 1.5 second warm-up and `EC_BENCH_FPS` sets the source refresh
rate and requested frame rate. Remote streams still honor the host's 60 fps
cap. For a high-refresh LAN check, run the following command.

```sh
EC_PROFILE=LAN EC_BENCH_FPS=144 cargo test --release --locked -p ec-core --test bad_network -- --ignored --nocapture
```

### FEC decision

**Video uses Reed-Solomon FEC, 20% by default, per frame.** Reasons:

- Without FEC, one lost datagram loses the frame, and recovery costs a
  keyframe request (1 RTT) plus a keyframe (5 to 10 times a normal frame),
  which is a visible stall and a burst that makes congestion worse.
- With 20% parity a frame of 40 datagrams survives 8 losses. At 4% random
  loss the test sees frames rebuilt by FEC and no stall.
- The host raises the parity with the loss it sees (twice the loss plus 10,
  from 2% loss, up to 50%), and gives keyframes 10 points more on a remote or
  lossy link (a lost keyframe freezes the picture until the next one), unless
  that would make the keyframe too big for the empty send queue.
- The cost is 20% more bandwidth. That is negligible on the LAN
  (~658 Mbit/s over Tailscale measured) and still fine remotely; the
  percentage is per subscription, so a remote or Wi-Fi client can ask for
  more and a wired one for less (0 disables it).
- Codec: `reed-solomon-simd` (Leopard, GF(2^16), SIMD on x86 and ARM, MIT
  AND BSD-3-Clause), one FEC block per frame up to 32768 shards.
  `reed-solomon-erasure` (the 8-bit codec closest to Sunshine's nanors) was
  rejected: no release since 2022, its repo is looking for maintainers, and
  it pins an unsound `lru`. The parity bytes are therefore not
  GameStream-compatible, which we do not need.

**Audio and microphone use no FEC.** A 10 ms packet fits in one datagram, so
FEC would mean sending everything twice; a lost packet is concealed by Opus
packet-loss concealment (piece 3/6). quinn also packs small datagrams queued
together into one UDP packet, so a parity datagram sent right behind its packet
would usually be lost with it. This can change per stream later without a
protocol change (`fec_percent` is in every header).

### Client camera and microphone

A client can send its microphone and camera to the host (a phone or tablet in mode 2).
Both are accepted from any connected client: no `Subscribe`, `Activate` or display
assignment is needed, and a client that is not the active station can send them.

- **Microphone**: Opus packets in kind 3 datagrams, as before. The host reports each
  packet with its bytes (`HostEvent::Microphone`).
- **Camera**: `CameraStart { camera_id: u8, codec, width: u16, height: u16, fps: u8 }`
  (type 19) on the control stream announces a camera; the frames follow in kind 4
  datagrams with `stream = camera_id` (0 for now), the same 28-byte header and the
  same per-frame FEC as video (`fec_percent` 20, at least 2 parity shards). Each
  datagram group is one encoded access unit (a keyframe can be several hundred KB).
  `CameraStop { camera_id }` (type 20) ends it. The phone sends H.264.
- The host handles a camera only when its `Capabilities.camera_input` is true. Then it
  reports `CameraStarted`, `CameraFrame` (bytes, keyframe flag, index, latency),
  `CameraFramesLost` and `CameraStopped`. `CameraStopped` is also reported when the
  client disconnects or a new connection from the same device replaces the old one.
  Camera datagrams from a client that has not sent `CameraStart` (or that has stopped
  the camera) are ignored. Because the control stream and the datagrams are
  independent, frames sent before the host processed `CameraStart` can be dropped.
- **No keyframe requests.** The host does not send `KeyframeRequest` for a camera.
  The sender produces a keyframe about once a second, and the host drops frames after
  a loss until the next one. A client announces its camera again after every
  reconnect and drops frames while it is disconnected.
- A host below minor 3 skips type 19 and 20 and ignores kind 4 datagrams, so a newer
  client is harmless to it; a client does not send either to a host below minor 3.
- **Host sinks.** Today the host only reports these events (the runner logs them). Planned:
  on Windows the microphone plays into a virtual microphone driver and the camera
  shows as a Media Foundation virtual camera; macOS and Linux sinks come later. A host
  without a sink leaves `camera_input` false.

## 8. Input

`Input` events (`ec-proto/src/input.rs`) follow moonlight-common-c's
`Limelight.h` so Sunshine's injection code can be ported without translation:
Windows virtual-key codes, modifier bits, mouse buttons 1-5, high-resolution
scroll (120 per notch), absolute positions scaled to a reference size, touch
phases, UTF-8 text. Gamepads are out of scope. Every event carries a
`display_id` and the sender's timestamp.

## 9. Clipboard

Text and PNG images flow in both directions between the station and its
active host. On a switch, the station pushes its current text or image to
the new host. The station's own desktop is also a slot. OS clipboard writes
carry a private marker, and the watcher also compares content digests to
avoid echoing writes. Text uses `ClipboardText` on the control stream and is
skipped above `MAX_CLIPBOARD_TEXT` (1,000,000 UTF-8 bytes). PNG images up to
64 MiB use `TransferKind::Image`.

A host with the clipboard on advertises it in `Capabilities` and shares it
with its clipboard peers: the active station and every connected client with
`Role::Extender`. An extender is a mirrored slot: text and images flow both
ways at all times, whichever slot its device shows. A copy on the host goes to
every peer. Text or an image received from a peer is written to the host
clipboard and forwarded to the other peers, never back to the sender and never
to a peer that already holds that content (same digest). A station that is also
an extender of the same host, as one device can be, receives each item on both
connections. It writes it once and does not send it back, because content equal
to its current clipboard is ignored. Files are announced to the active station
only, and a station exchanges files only with its active slot.

At protocol minor 2, `ClipboardFiles { seq, files, folders }` (type 14)
announces the host's latest file copy. Each file entry contains a base name
and size in bytes. The sender keeps the actual paths. The station uses
`ClipboardFetch { seq }` (type 15) to request the announced files from their
source host when switching slots. The source may already be inactive. It
responds only to the announcement's recipient, for the current sequence.
The response uses `TransferKind::ClipboardFile { batch, index, count }` with
`batch` equal to the requested `seq` and zero-based indexes. Minor-2 peers
only send these messages and transfer kinds to peers that advertise support.

The station stores a fetched batch under its incoming directory and
forwards it as one new batch, or puts the received paths on its own
clipboard when switching to its desktop. Copies made on the station can
be sent directly from their local paths. The move runs in the background.
A newer clipboard change supersedes an older move. Folders are skipped
with a notice. A file batch above 1 GiB or 4,096 file entries is skipped.
The receiver applies a batch only after all its entries arrive.

Each image or file uses one bidirectional stream at the lowest priority:

1. Sender -> `TransferOffer { kind, name, mime, size }`.
2. Receiver -> `TransferReply::Accept` or `Reject { reason }`.
3. Sender -> exactly `size` bytes, then their 32-byte SHA-256 digest.
4. Receiver -> `Done` after storage, or `Failed { reason }`.

The sender checks the entire batch size before opening a stream. The
receiver checks declared sizes against the aggregate limit before accepting
bytes. Each received batch gets a unique directory inside
`<incoming>/clipboard/`. The receiver sanitizes names and reserves them
atomically. Duplicate names get a ` (n)` suffix. At startup, the clipboard
runner removes program-created batch directories older than 24 hours.
Temporary PNG files are removed after clipboard application.

## 10. Future Android and iPhone clients

`ec-proto` is pure Rust without I/O, and `ec-core` uses only portable
crates (`quinn`, `rustls` with `ring`, `tokio`). A mobile client reuses both
and adds only the platform layer:

- Android: build `ec-core` as a `cdylib` for `aarch64-linux-android`, expose a
  small API (connect, subscribe, send input, poll events) through JNI or
  UniFFI; decode with `MediaCodec`, show on a `SurfaceView`.
- iPhone and iPad: build a static library for `aarch64-apple-ios`, expose the
  same API through UniFFI or a C header; decode with VideoToolbox.
- The protocol already covers them: role `Extender`, capability
  announcement for screen size and decoders, touch and pen input, per-display
  subscriptions, per-subscription FEC for Wi-Fi or cellular. Mobile apps also
  need to handle background suspension (the reconnect path covers it) and,
  for remote use, the Tailscale app on the device.

## 11. Measured on loopback (a Linux PC, piece 2)

`cargo run --release -p ec-core --example loopback_latency`. Host, station and
extender in one process on `127.0.0.1`. One-way numbers use the shared
process clock. This is protocol and stack overhead only; LAN and Tailscale
numbers come in piece 3. Results are in the PR description.
