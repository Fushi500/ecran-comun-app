package app.ecrancomun

import java.net.SocketTimeoutException
import java.nio.ByteBuffer

/**
 * The Rust core (`crates/ec-android/src/jni_api.rs`). Errors come back as
 * `RuntimeException` with a readable message unless documented otherwise. `open`, `pair`, `probe`, `start` and `stop`
 * block on the network: call them on [Background], never on the UI thread.
 */
object Native {
    init {
        System.loadLibrary("ec_android")
    }

    /**
     * Opens the identity, host list and setups under [stateDir]; returns this device's
     * fingerprint. [product] is a product code ([DeviceKind]) and [sure] whether it is certain.
     */
    external fun open(stateDir: String, deviceName: String, product: Int, sure: Boolean): String

    /**
     * [addr] is `ip` or `ip:port`. Returns the new host entry as JSON.
     * @throws SocketTimeoutException only if the handshake timed out before sending a pairing request.
     */
    @Throws(SocketTimeoutException::class)
    external fun pair(addr: String, pin: String): String

    /** JSON array of `{name, addr, fingerprint, last_display}`. */
    external fun hosts(): String

    external fun forget(fingerprint: String)

    external fun setLastDisplay(fingerprint: String, displayId: Int)

    /** JSON array of `{id, name, width, height, refresh_hz, is_virtual}`. */
    external fun probe(fingerprint: String, revision: Long): String

    /**
     * [role] 0 station, 1 extender. [mirror] watches the display beside its owner (no audio,
     * no input). Returns a session handle.
     */
    external fun start(
        fingerprint: String,
        role: Int,
        displayId: Int,
        maxWidth: Int,
        maxHeight: Int,
        maxKbps: Int,
        maxFps: Int,
        synthetic: Boolean,
        video: Boolean,
        audio: Boolean,
        mirror: Boolean,
    ): Long

    /**
     * Connect before leaving: starts a session to [fingerprint] on the first of [candidates]
     * its host accepts, then stops every earlier viewer session (those on the same host
     * first). Returns `{"handle", "display"}`; throws with the line to show when the host
     * refuses or does not answer within [timeoutMs], and viewers on other hosts keep running.
     * If [viewer] already shows the requested screen, its handle is returned unchanged.
     */
    external fun handover(
        fingerprint: String,
        role: Int,
        candidates: IntArray,
        maxWidth: Int,
        maxHeight: Int,
        maxKbps: Int,
        maxFps: Int,
        synthetic: Boolean,
        audio: Boolean,
        mirror: Boolean,
        timeoutMs: Int,
        viewer: Long,
        revision: Long,
    ): String

    /** One call of the menu page, `{"name", "args"}`; returns `{"value"}` or `{"error"}`. */
    external fun controlCall(call: String): String

    /** The menu's `state` event: `{"ok": true, "state"}` or `{"ok": false, "error"}`. */
    external fun controlState(): String

    /** The next setups action (`open`, `close`, `notice`) as JSON, or null after [timeoutMs]. */
    external fun controlNext(timeoutMs: Int): String?

    /**
     * Bytes written (> 0); 0 timeout; -1 stopped; -2 buffer too small (`meta[0]` is the
     * size needed). `meta` = [flags (bit 0 keyframe), index, latency_us, received_at ns].
     */
    external fun nextVideo(handle: Long, buf: ByteBuffer, meta: LongArray, timeoutMs: Int): Int

    /** Interleaved stereo samples written (960 per packet); 0 timeout; -1 stopped. */
    external fun nextAudio(handle: Long, pcm: ShortArray, timeoutMs: Int): Int

    /** A JSON event, null on timeout, `{"type":"stopped"}` once stopped. */
    external fun nextEvent(handle: Long, timeoutMs: Int): String?

    external fun mousePosition(handle: Long, displayId: Int, x: Int, y: Int, refWidth: Int, refHeight: Int)

    external fun mouseButton(handle: Long, displayId: Int, button: Int, pressed: Boolean)

    external fun scroll(handle: Long, displayId: Int, amount: Int, horizontal: Boolean)

    external fun key(handle: Long, displayId: Int, vk: Int, down: Boolean, modifiers: Int)

    external fun text(handle: Long, displayId: Int, text: String)

    /** Put [text] on the host's clipboard (the host must run with `--clipboard`). */
    external fun clipboardText(handle: Long, text: String)

    external fun requestKeyframe(handle: Long, displayId: Int)

    external fun ping(handle: Long)

    external fun sendMicPcm(handle: Long, pcm: ShortArray, count: Int)

    /** Announce the camera (0 H.264, 1 HEVC); the core repeats it after every reconnect. */
    external fun cameraStart(handle: Long, width: Int, height: Int, fps: Int, codec: Int)

    /** One encoded access unit: [size] bytes of the direct [buf] from [offset] (copied). */
    external fun sendCamera(handle: Long, buf: ByteBuffer, offset: Int, size: Int, keyframe: Boolean, ptsUs: Long)

    external fun cameraStop(handle: Long)

    external fun stop(handle: Long)

    /**
     * Checks [signature] (the bytes of `manifest.json.sig`) over [manifest] (the bytes of
     * `manifest.json`) with the release key compiled into the library. Returns the newer APK
     * as JSON `{build, versionCode, commit, path, sha256, size}`, or null when the manifest
     * has none newer than [versionCode]. Throws on a bad signature or manifest, and when this
     * build has no release key yet. No network; safe on any thread.
     */
    external fun updateCheck(manifest: ByteArray, signature: ByteArray, versionCode: Long): String?
}
