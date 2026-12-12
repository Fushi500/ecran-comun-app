package app.ecrancomun

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import org.json.JSONObject
import java.nio.ByteBuffer

private const val TAG = "EcranComun"

/**
 * Pulls HEVC frames from the core and decodes them onto [surface] with the lowest latency
 * the decoder allows: every output buffer is rendered as soon as it is ready. The Rust
 * side starts the stream at a keyframe. In synthetic mode frames are only counted.
 */
internal class VideoThread(
    private val handle: Long,
    private val displayId: Int,
    private val surface: Surface?,
    private val width: Int,
    private val height: Int,
    /** Used when the decoder cannot take [width] x [height] (the host scales to fit). */
    private val fallbackWidth: Int,
    private val fallbackHeight: Int,
    private val fps: Int,
    private val synthetic: Boolean,
    private val picture: ViewerPicture.Decoder,
    private val listener: Listener,
) : Thread("ec-video") {
    interface Listener {
        /** Called on this thread when the decoded picture size is known or changes. */
        fun onVideoSize(width: Int, height: Int)

        /** A real frame reached the surface. Format changes alone cannot make input safe. */
        fun onFirstFrame(receivedUs: Long)

        fun onDecoderReset()

        fun onDecoderError(message: String)
    }

    @Volatile
    private var running = true

    fun quit() {
        running = false
    }

    override fun run() {
        var buf = ByteBuffer.allocateDirect(1 shl 20)
        val meta = LongArray(4)
        val info = MediaCodec.BufferInfo()
        var frames = 0L
        var codec: MediaCodec? = null
        // A thread restarted on a live session (new surface) gets P-frames first, and a
        // fresh session's first frame is a keyframe anyway: always start by waiting.
        var waitKeyframe = true
        var lastRequestAt = 0L
        var inFlight = 0
        var drainTimeouts = 0
        try {
            if (!synthetic) {
                codec = createCodec() ?: return
            }
            while (running) {
                // While frames are in flight inside MediaCodec, poll tightly (2 ms, capped
                // at MAX_DRAIN_TIMEOUTS = 10 ms total) so sparse/idle transitions render as
                // soon as the hardware decoder finishes instead of stalling up to 20 ms.
                val pollMs = if (codec != null && inFlight > 0 && drainTimeouts < MAX_DRAIN_TIMEOUTS) 2 else 20
                val n = Native.nextVideo(handle, buf, meta, pollMs)
                if (!running || n == -1) break
                if (n == -2) {
                    buf = ByteBuffer.allocateDirect(roundUp(meta[0]))
                    continue
                }
                if (n > 0) {
                    frames++
                    if (synthetic) {
                        if (frames % 300 == 0L) Log.i(TAG, "synthetic frames: $frames")
                        if (picture.firstOutput(meta[3] / 1000)) listener.onFirstFrame(meta[3] / 1000)
                    }
                }
                val c = codec ?: continue
                try {
                    val keyframe = meta[0] and 1L != 0L
                    if (n > 0 && (!waitKeyframe || keyframe)) {
                        val fed = feed(c, buf, n, meta[3] / 1000, keyframe, info) { drained ->
                            inFlight = maxOf(0, inFlight - drained)
                            drainTimeouts = 0
                        }
                        waitKeyframe = !fed
                        inFlight = if (fed) inFlight + 1 else 0
                        drainTimeouts = 0
                        // Give the first submitted picture time to appear before requesting another.
                        if (fed && picture.waiting) lastRequestAt = SystemClock.uptimeMillis()
                    }
                    // MediaCodec can fail while draining a still image too. Recover through
                    // the same path even when no further input frames are arriving.
                    val drained = drain(c, info)
                    if (drained > 0) {
                        inFlight = maxOf(0, inFlight - drained)
                        drainTimeouts = 0
                    } else if (n == 0 && inFlight > 0 && drainTimeouts < MAX_DRAIN_TIMEOUTS) {
                        drainTimeouts++
                    }
                    // An idle desktop may never send another change. Retry until a fresh
                    // picture has actually reached the surface, then leave it alone.
                    if (waitKeyframe || (n == 0 && picture.waiting)) {
                        val now = SystemClock.uptimeMillis()
                        if (now - lastRequestAt >= KEYFRAME_RETRY_MS) {
                            lastRequestAt = now
                            Native.requestKeyframe(handle, displayId)
                        }
                    }
                } catch (e: IllegalStateException) {
                    // MediaCodec.CodecException is an IllegalStateException.
                    if (!running) break
                    Log.w(TAG, "decoder failed, recreating it", e)
                    SessionLog.line("decoder failed, recreating it")
                    listener.onDecoderReset()
                    release(c)
                    codec = createCodec() ?: break
                    waitKeyframe = true
                    inFlight = 0
                    drainTimeouts = 0
                    lastRequestAt = SystemClock.uptimeMillis()
                    Native.requestKeyframe(handle, displayId)
                }
            }
        } finally {
            codec?.let { release(it) }
            Log.i(TAG, "video thread ends after $frames frames")
            SessionLog.line("video thread ends after $frames frames")
        }
    }

    /** Copy one frame into an input buffer. False when it had to be dropped. */
    private fun feed(
        c: MediaCodec,
        frame: ByteBuffer,
        size: Int,
        ptsUs: Long,
        keyframe: Boolean,
        info: MediaCodec.BufferInfo,
        onDrained: (Int) -> Unit,
    ): Boolean {
        var index = -1
        for (attempt in 0 until 10) {
            index = c.dequeueInputBuffer(5_000)
            if (index >= 0 || !running) break
            val drained = drain(c, info)
            if (drained > 0) onDrained(drained)
        }
        if (index < 0) return false
        val input = c.getInputBuffer(index)
        if (input == null || input.capacity() < size) {
            c.queueInputBuffer(index, 0, 0, ptsUs, 0)
            return false
        }
        input.clear()
        frame.position(0).limit(size)
        input.put(frame)
        frame.clear()
        c.queueInputBuffer(index, 0, size, ptsUs, if (keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
        return true
    }

    /** Render every ready output at once: no pacing, lowest latency. Returns rendered count. */
    private fun drain(c: MediaCodec, info: MediaCodec.BufferInfo): Int {
        var rendered = 0
        while (true) {
            val index = c.dequeueOutputBuffer(info, 0)
            when {
                index >= 0 -> {
                    val frame = info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0
                    c.releaseOutputBuffer(index, frame)
                    if (frame && picture.firstOutput(info.presentationTimeUs)) {
                        listener.onFirstFrame(info.presentationTimeUs)
                    }
                    rendered++
                }
                index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> reportSize(c.outputFormat)
                index == MediaCodec.INFO_TRY_AGAIN_LATER -> return rendered
                // INFO_OUTPUT_BUFFERS_CHANGED: nothing to do with getOutputBuffer().
            }
        }
    }

    private fun reportSize(format: MediaFormat) {
        var w = format.getInteger(MediaFormat.KEY_WIDTH)
        var h = format.getInteger(MediaFormat.KEY_HEIGHT)
        if (format.containsKey("crop-right") && format.containsKey("crop-left")) {
            w = format.getInteger("crop-right") - format.getInteger("crop-left") + 1
        }
        if (format.containsKey("crop-bottom") && format.containsKey("crop-top")) {
            h = format.getInteger("crop-bottom") - format.getInteger("crop-top") + 1
        }
        Log.i(TAG, "decoder output ${w}x$h")
        SessionLog.line("decoder output ${w}x$h")
        if (w > 0 && h > 0) listener.onVideoSize(w, h)
    }

    /** The first decoder candidate that configures and starts; failed ones are released. */
    private fun createCodec(): MediaCodec? {
        val target = surface ?: return null
        val candidates = decoderCandidates()
        if (candidates.isEmpty()) {
            listener.onDecoderError("no HEVC decoder")
            return null
        }
        var lastError: Exception? = null
        for (info in candidates) {
            var codec: MediaCodec? = null
            try {
                codec = MediaCodec.createByCodecName(info.name)
                val caps = info.getCapabilitiesForType(MIME)
                val (w, h) = if (caps.videoCapabilities?.isSizeSupported(width, height) != false) {
                    width to height
                } else {
                    fallbackWidth to fallbackHeight
                }
                val format = MediaFormat.createVideoFormat(MIME, w, h)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                    caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
                ) {
                    format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
                format.setInteger(MediaFormat.KEY_PRIORITY, 0)
                format.setInteger(MediaFormat.KEY_OPERATING_RATE, fps)
                format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxOf(w * h, 1 shl 20))
                codec.configure(format, target, null, 0)
                codec.start()
                Log.i(TAG, "decoder ${info.name} (hardware=${info.isHardwareAccelerated}) ${w}x$h @ $fps fps")
                SessionLog.line("decoder ${info.name} (hardware=${info.isHardwareAccelerated}) ${w}x$h @ $fps fps")
                return codec
            } catch (e: Exception) {
                Log.w(TAG, "decoder ${info.name} failed to start, trying the next one", e)
                SessionLog.line("decoder ${info.name} failed to start, trying the next one")
                codec?.let { release(it) }
                lastError = e
            }
        }
        listener.onDecoderError(lastError?.readable() ?: "no usable HEVC decoder")
        return null
    }

    private fun release(c: MediaCodec) {
        runCatching { c.stop() }
        runCatching { c.release() }
    }

    companion object {
        const val MIME = MediaFormat.MIMETYPE_VIDEO_HEVC

        const val KEYFRAME_RETRY_MS = 300L
        /** Cap tight 2 ms drain polling to 10 ms total when a decoder buffers input frames. */
        const val MAX_DRAIN_TIMEOUTS = 5

        /**
         * HEVC decoders in the order to try: hardware first, software last. Decoders that
         * need secure playback (DRM) cannot render plain frames and are left out.
         */
        fun decoderCandidates(): List<MediaCodecInfo> =
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
                .filter { !it.isEncoder && it.supportedTypes.any { type -> type.equals(MIME, ignoreCase = true) } }
                .filterNot { info ->
                    runCatching {
                        info.getCapabilitiesForType(MIME)
                            .isFeatureRequired(MediaCodecInfo.CodecCapabilities.FEATURE_SecurePlayback)
                    }.getOrDefault(true)
                }
                .sortedWith(compareByDescending<MediaCodecInfo> { it.isHardwareAccelerated }.thenBy { it.isSoftwareOnly })

        private fun roundUp(size: Long): Int {
            var capacity = 1 shl 20
            while (capacity < size && capacity < (1 shl 30)) capacity = capacity shl 1
            return capacity
        }
    }
}

/**
 * Plays the host's audio (48 kHz stereo PCM from the core). The core's jitter buffer holds
 * the cushion and hands out 10 ms of audio (or concealment) every call, so the track stays
 * fed; the jitter buffer owns the latency, and the blocking write paces the loop.
 */
class AudioThread(private val handle: Long) : Thread("ec-audio") {
    @Volatile
    private var running = true

    fun quit() {
        running = false
    }

    override fun run() {
        var track = openTrack() ?: return
        val pcm = ShortArray(PACKET_SAMPLES * 2)
        try {
            while (running) {
                val n = Native.nextAudio(handle, pcm, 50)
                if (n < 0) break
                if (n == 0) continue
                val written = track.write(pcm, 0, n, AudioTrack.WRITE_BLOCKING)
                when {
                    written > 0 -> {}
                    written == AudioTrack.ERROR_DEAD_OBJECT -> {
                        // The output route changed (headphones, Bluetooth): start a new track.
                        Log.w(TAG, "audio track died, recreating it")
                        SessionLog.line("audio track died, recreating it")
                        closeTrack(track)
                        track = openTrack() ?: return
                    }
                    // Nothing was written (or an error): do not spin on the core's buffer.
                    else -> sleep(10)
                }
            }
        } finally {
            closeTrack(track)
            Log.i(TAG, "audio thread ends")
            SessionLog.line("audio thread ends")
        }
    }

    private fun openTrack(): AudioTrack? = try {
        createTrack().also {
            // A new track takes writes instantly until it is full; fill it with silence so
            // those writes do not drain the core's jitter buffer.
            it.write(ShortArray(it.bufferSizeInFrames * CHANNELS), 0, it.bufferSizeInFrames * CHANNELS, AudioTrack.WRITE_NON_BLOCKING)
            it.play()
        }
    } catch (e: Exception) {
        Log.e(TAG, "no audio track", e)
        SessionLog.line("no audio track")
        null
    }

    private fun closeTrack(track: AudioTrack) {
        runCatching { track.pause() }
        runCatching { track.flush() }
        track.release()
    }

    private fun createTrack(): AudioTrack {
        val minBuffer = AudioTrack.getMinBufferSize(SAMPLE_RATE, AudioFormat.CHANNEL_OUT_STEREO, AudioFormat.ENCODING_PCM_16BIT)
        return AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                    .build(),
            )
            .setAudioFormat(
                AudioFormat.Builder()
                    .setSampleRate(SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .build(),
            )
            .setBufferSizeInBytes(maxOf(minBuffer * 2, MIN_TRACK_FRAMES * CHANNELS * 2))
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .setTransferMode(AudioTrack.MODE_STREAM)
            .build()
    }

    companion object {
        const val SAMPLE_RATE = 48_000
        const val CHANNELS = 2
        /** Interleaved samples per 10 ms packet from the core (480 frames). */
        const val PACKET_SAMPLES = 960
        /** The track holds at least 30 ms (still floored by minBuffer * 2). */
        const val MIN_TRACK_FRAMES = SAMPLE_RATE * 30 / 1000
    }
}

/** Hands the core's events to [onEvent] (on this thread) until the session stops. */
class EventThread(private val handle: Long, private val onEvent: (JSONObject) -> Unit) : Thread("ec-events") {
    @Volatile
    private var running = true

    fun quit() {
        running = false
    }

    override fun run() {
        while (running) {
            val event = try {
                Native.nextEvent(handle, 250)?.let(::JSONObject)
            } catch (e: Exception) {
                Log.w(TAG, "event read failed", e)
                SessionLog.line("event read failed")
                null
            } ?: continue
            if (event.optString("type") == "stopped") break
            onEvent(event)
        }
    }
}
