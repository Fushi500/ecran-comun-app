package app.ecrancomun

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewerPictureTest {
    private val picture = ViewerPicture()
    private val decoder = picture.Decoder()

    @Test
    fun aConnectionAloneDoesNotEnableInput() {
        picture.onConnected()
        assertFalse(picture.ready)
        assertTrue(decoder.firstOutput(10))
        picture.onDisplayed(10)
        assertTrue(picture.ready)
        // A static screen needs no further keyframes or callbacks.
        assertFalse(decoder.waiting)
        repeat(600) { assertFalse(decoder.firstOutput(11L + it)) }
        assertTrue(picture.ready)
    }

    @Test
    fun aPreconnectedSessionCanDeliverItsOnlyFrameBeforeTheEvent() {
        assertTrue(decoder.firstOutput(10))
        picture.onDisplayed(10)
        assertFalse(picture.ready)
        picture.onConnected()
        assertTrue(picture.ready)
    }

    @Test
    fun reconnectRejectsOldOutputAndDelayedCallbacksWithoutRestartingTheDecoder() {
        picture.onConnected()
        assertTrue(decoder.firstOutput(10))
        picture.reset(disconnected = true, nowUs = 20)
        picture.onConnected()
        picture.onDisplayed(10) // Old callback already posted to the UI thread.
        assertFalse(picture.ready)
        assertFalse(decoder.firstOutput(19)) // Still queued in the codec.
        assertFalse(decoder.firstOutput(20))
        assertTrue(decoder.waiting)
        assertTrue(decoder.firstOutput(21))
        picture.onDisplayed(21)
        assertTrue(picture.ready)
    }

    @Test
    fun repeatedDropsRequireTheLatestPictureAndConnection() {
        picture.onConnected()
        repeat(100) { cycle ->
            val now = cycle * 10L + 1
            assertTrue(decoder.firstOutput(now))
            picture.onDisplayed(now)
            assertTrue(picture.ready)
            picture.reset(disconnected = true, nowUs = now + 1)
            assertFalse(picture.ready)
            assertTrue(decoder.firstOutput(now + 2))
            picture.onDisplayed(now + 2)
            assertFalse(picture.ready)
            picture.reset(disconnected = true, nowUs = now + 3)
            picture.onConnected()
            assertFalse(picture.ready)
        }
    }

    @Test
    fun replacingASurfaceRetainsTheConnectionButRequiresNewOutput() {
        picture.onConnected()
        picture.onDisplayed(5)
        picture.reset(disconnected = false, nowUs = 10)
        assertFalse(picture.ready)
        val replacement = picture.Decoder()
        assertFalse(replacement.firstOutput(9))
        assertTrue(replacement.firstOutput(11))
        picture.onDisplayed(11)
        assertTrue(picture.ready)
    }
}
