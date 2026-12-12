package app.ecrancomun

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer

class PeripheralMathTest {
    private val sps = byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F)
    private val pps = byteArrayOf(0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C)
    private val idr = byteArrayOf(0, 0, 0, 1, 0x65, 0x11, 0x22, 0x33)
    private val pSlice = byteArrayOf(0, 0, 0, 1, 0x41, 0x44, 0x55)

    /** A direct buffer with [junk] bytes before [data], as a codec output buffer can have. */
    private fun direct(data: ByteArray, junk: Int = 0): ByteBuffer =
        ByteBuffer.allocateDirect(junk + data.size + 4).apply {
            position(junk)
            put(data)
            clear()
        }

    private fun bytesOf(out: CameraFramer.Out): ByteArray {
        val copy = ByteArray(out.size)
        out.buf.duplicate().apply { position(out.offset) }.get(copy)
        return copy
    }

    @Test
    fun configIsHeldAndPrependedToTheNextKeyframe() {
        val framer = CameraFramer()
        assertNull(framer.process(direct(sps + pps), 0, sps.size + pps.size, isConfig = true, keyframe = false))
        val out = framer.process(direct(idr, junk = 5), 5, idr.size, isConfig = false, keyframe = true)!!
        assertTrue(out.keyframe)
        assertArrayEquals(sps + pps + idr, bytesOf(out))
    }

    @Test
    fun deltaFramesPassThroughUntouched() {
        val framer = CameraFramer()
        framer.process(direct(sps + pps), 0, sps.size + pps.size, isConfig = true, keyframe = false)
        val buf = direct(pSlice, junk = 3)
        val out = framer.process(buf, 3, pSlice.size, isConfig = false, keyframe = false)!!
        assertSame(buf, out.buf)
        assertEquals(3, out.offset)
        assertEquals(pSlice.size, out.size)
        assertFalse(out.keyframe)
    }

    @Test
    fun everyKeyframeWithoutHeadersGetsThem() {
        val framer = CameraFramer()
        framer.process(direct(sps + pps), 0, sps.size + pps.size, isConfig = true, keyframe = false)
        framer.process(direct(idr), 0, idr.size, isConfig = false, keyframe = true)
        val second = framer.process(direct(idr), 0, idr.size, isConfig = false, keyframe = true)!!
        assertArrayEquals(sps + pps + idr, bytesOf(second))
    }

    @Test
    fun keyframesThatAlreadyCarrySpsAreNotDoubled() {
        val framer = CameraFramer()
        framer.process(direct(sps + pps), 0, sps.size + pps.size, isConfig = true, keyframe = false)
        val withHeaders = sps + pps + idr
        val out = framer.process(direct(withHeaders), 0, withHeaders.size, isConfig = false, keyframe = true)!!
        assertArrayEquals(withHeaders, bytesOf(out))
    }

    @Test
    fun aKeyframeBeforeAnyConfigIsSentAsIs() {
        val out = CameraFramer().process(direct(idr), 0, idr.size, isConfig = false, keyframe = true)!!
        assertArrayEquals(idr, bytesOf(out))
    }

    @Test
    fun largeKeyframesGrowTheScratchBuffer() {
        val framer = CameraFramer()
        framer.process(direct(sps + pps), 0, sps.size + pps.size, isConfig = true, keyframe = false)
        val big = idr + ByteArray(400_000) { 7 }
        val out = framer.process(direct(big), 0, big.size, isConfig = false, keyframe = true)!!
        assertEquals(sps.size + pps.size + big.size, out.size)
        assertArrayEquals(sps + pps + big, bytesOf(out))
    }

    @Test
    fun monoIsDuplicatedIntoStereo() {
        val out = ShortArray(8)
        val n = Pcm.toStereo(shortArrayOf(1, -2, 3, 0), frames = 3, channels = 1, out = out)
        assertEquals(6, n)
        assertArrayEquals(shortArrayOf(1, 1, -2, -2, 3, 3, 0, 0), out)
    }

    @Test
    fun stereoIsCopied() {
        val out = ShortArray(4)
        assertEquals(4, Pcm.toStereo(shortArrayOf(5, 6, 7, 8), frames = 2, channels = 2, out = out))
        assertArrayEquals(shortArrayOf(5, 6, 7, 8), out)
    }

    @Test
    fun peakLevelInDbfs() {
        assertEquals(0.0, Pcm.peakDbfs(shortArrayOf(0, Short.MIN_VALUE, 5), 3), 0.001)
        assertEquals(-6.02, Pcm.peakDbfs(shortArrayOf(16384, -100), 2), 0.01)
        assertEquals(Pcm.FLOOR_DBFS, Pcm.peakDbfs(shortArrayOf(0, 0), 2), 0.0)
    }
}
