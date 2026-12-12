# Checking video and reconnects on Linux

Use an optimized build to measure frame delivery. A debug encoder can miss the
real-time budget while drawing the test page. See the [build requirements](../CONTRIBUTING.md#linux).
Keep test output private. It contains temporary device identities and logs.

## Pairing and second screens

Exercise a fresh station, two independent identities and host shutdown without a
desktop session. This needs SDL 3 with an offscreen OpenGL renderer.

```sh
cargo test --locked -p ecran-comun --test station_onboarding -- --include-ignored --test-threads=1
```

For the hardware check, use a [second device](setups.md). Start with **Open** on
Android or select the computer on a desktop. Return to the local screen, then use
**Extend**. Move a window over the edge, put the display on the other side, and
disconnect. Confirm the extra output disappears and the original desktop remains.
Try an unreachable computer and a host without virtual display support. An explicit
**Extend** request should never open the main desktop.

### Three-screen regression check

Use [two computers, a laptop and a tablet](setups.md#three-screens-two-computers).
Drag one window from the main screen to the laptop, back, then to the tablet and
back again. Verify its position on each display. Pin one extension, switch the
main computer twice and confirm only the following display moves. Turn off the
laptop display and confirm another remote layout does not reopen it.

On Android, freeze a moving picture and resume it. Mirror once while another
viewer is watching and once with no main viewer. Check that the waiting screen
offers a way back. The offline UI tests simulate available, current, absent
and unreachable GitHub releases. Test an actual download only after publishing
a signed APK to the intended repository.

## Measure the video stream

The local check needs a VA-API HEVC encoder, a working `ffmpeg` command with HEVC
decoding, and a free loopback UDP port. The test streams a generated 2560 × 1440
page with text, gradients and fine lines. It does not capture your desktop.

```sh
cargo build --release --locked -p ecran-comun
export EC_QUALITY_OUT="$(mktemp -d)"
XDG_RUNTIME_DIR="$EC_QUALITY_OUT" scripts/quality/run.sh linux linux
cat "$EC_QUALITY_OUT/metrics.txt"
```

Choose a **fresh output directory for each run**. The script replaces its test
host and client state there. To choose another port, set `EC_QUALITY_PORT`.

The first scroll measures delivery against a 60 fps source. Look for at least
57 fps, a 95th-percentile frame interval of at most 25 ms and static text luma
SSIM of at least 0.985. The second scroll deliberately drops 5% of packets for
one second. Check the recovery time and how many frames were repaired or lost.
Repeat with the same power mode and background load. Local results describe the
encoder, transport and decoder on this machine. A Tailscale route and the viewing
device can change latency and frame pacing.

## Check the Linux GPU

The viewer uses hardware decoding and copies the decoded frames through system
memory for presentation. This is the default even when EGL can import DMA-BUFs.
Set `EC_ZERO_COPY=1` to try experimental direct presentation. If importing fails,
the viewer switches back to copying. Unset the variable to restore the default.

If only one DRM render node is visible, the host and viewer select it automatically.
On a multi-GPU computer the host defaults to `/dev/dri/renderD128`. The viewer
uses the VA-API default, or tries the display GPU first for direct presentation.
Set `EC_VAAPI_DEVICE=/dev/dri/renderD129` to choose a different render node for
capture, encoding and decoding. Check the path on your machine first. A missing
or invalid override is an error. Restart the affected host or viewer after changing
its environment. Your compositor and the SDL window can still use the display GPU.

On EGL systems with DMA-BUF import, compare both rendering paths using the stream
from the previous check.

```sh
SDL_VIDEO_DRIVER=offscreen SDL_AUDIO_DRIVER=dummy \
  EC_TEST_HEVC="$EC_QUALITY_OUT/stream.hevc" \
  cargo test --locked -p ec-client --lib zero_copy_draws -- --ignored --nocapture
```

If reporting a problem, include the GPU model, driver, resolution, refresh rate,
type of connection and the relevant metrics. Remove addresses, device names,
fingerprints, PINs and screen content. Never upload the entire test directory.
