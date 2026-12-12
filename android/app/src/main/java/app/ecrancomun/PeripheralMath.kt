package app.ecrancomun

import java.nio.ByteBuffer
import kotlin.math.abs
import kotlin.math.log10

/** PCM helpers for the microphone; plain JVM code, unit tested. */
object Pcm {
    /** Quietest level reported, for silence. */
    const val FLOOR_DBFS = -96.0

    /**
     * Interleaved stereo from [frames] frames of [channels]-channel input: mono is
     * duplicated, stereo copied, more channels keep the first two. Returns samples written.
     */
    fun toStereo(input: ShortArray, frames: Int, channels: Int, out: ShortArray): Int {
        val n = minOf(frames, input.size / channels.coerceAtLeast(1), out.size / 2)
        when (channels) {
            1 -> for (i in 0 until n) {
                out[2 * i] = input[i]
                out[2 * i + 1] = input[i]
            }
            2 -> System.arraycopy(input, 0, out, 0, 2 * n)
            else -> for (i in 0 until n) {
                out[2 * i] = input[i * channels]
                out[2 * i + 1] = input[i * channels + 1]
            }
        }
        return 2 * n
    }

    /** Peak level of the first [count] samples in dBFS (0 is full scale). */
    fun peakDbfs(samples: ShortArray, count: Int): Double {
        var peak = 0
        for (i in 0 until minOf(count, samples.size)) {
            val v = abs(samples[i].toInt())
            if (v > peak) peak = v
        }
        if (peak == 0) return FLOOR_DBFS
        return (20 * log10(peak / 32768.0)).coerceAtLeast(FLOOR_DBFS)
    }
}

/**
 * Turns H.264 encoder output into the access units the host gets. The codec-config buffer
 * (SPS/PPS) is never sent on its own: it is held and put in front of every keyframe that
 * does not already carry an SPS (encoders that honor PREPEND_HEADER_TO_SYNC_FRAMES do).
 */
class CameraFramer {
    /** What to send: [size] bytes of [buf] starting at [offset]. */
    class Out(val buf: ByteBuffer, val offset: Int, val size: Int, val keyframe: Boolean)

    private var config: ByteArray? = null
    private var scratch: ByteBuffer = ByteBuffer.allocateDirect(256 * 1024)

    /** [buf] is a direct buffer; [offset]/[size] come from the codec's BufferInfo. */
    fun process(buf: ByteBuffer, offset: Int, size: Int, isConfig: Boolean, keyframe: Boolean): Out? {
        if (size <= 0) return null
        if (isConfig) {
            config = ByteArray(size).also { bytes -> buf.duplicate().apply { position(offset) }.get(bytes) }
            return null
        }
        val header = config
        if (!keyframe || header == null || hasSps(buf, offset, size)) return Out(buf, offset, size, keyframe)
        val total = header.size + size
        if (scratch.capacity() < total) scratch = ByteBuffer.allocateDirect(Integer.highestOneBit(total) shl 1)
        scratch.clear()
        scratch.put(header)
        scratch.put(buf.duplicate().apply { limit(offset + size); position(offset) })
        return Out(scratch, 0, total, true)
    }

    companion object {
        /** True when an Annex-B access unit has an SPS (NAL type 7) before its first slice. */
        fun hasSps(buf: ByteBuffer, offset: Int, size: Int): Boolean {
            val end = offset + size
            var i = offset
            while (i + 3 < end) {
                if (buf.get(i).toInt() == 0 && buf.get(i + 1).toInt() == 0 && buf.get(i + 2).toInt() == 1) {
                    when (buf.get(i + 3).toInt() and 0x1F) {
                        7 -> return true
                        1, 5 -> return false
                    }
                    i += 3
                } else {
                    i++
                }
            }
            return false
        }
    }
}
