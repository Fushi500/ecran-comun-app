package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PictureFreezeTest {
    private val events = mutableListOf<String>()
    private val copies = mutableListOf<(String?) -> Unit>()
    private val freeze: PictureFreeze<String> = PictureFreeze(
        releaseInput = { events += "release ${freeze.active}" },
        changed = { events += if (!freeze.active) "live" else freeze.frame ?: "copying" },
        failed = { events += "failed" },
    )

    @Test
    fun releasePrecedesInputBlockAndResumeDiscardsPicture() {
        freeze.freeze { _, complete -> copies += complete }
        assertTrue(freeze.active)
        assertNull(freeze.frame)
        freeze.freeze { _, complete -> copies += complete }
        copies.single()("still")
        assertTrue(freeze.active)
        assertEquals("still", freeze.frame)
        freeze.clear()
        freeze.clear()
        assertFalse(freeze.active)
        assertNull(freeze.frame)
        assertEquals(listOf("release false", "copying", "still", "live"), events)
    }

    @Test
    fun aPreviousSurfaceCannotRestoreOrCancelAnotherScreensFreeze() {
        lateinit var stillCurrent: () -> Boolean
        freeze.freeze { current, complete ->
            stillCurrent = current
            copies += complete
        }
        assertTrue(stillCurrent())
        freeze.clear()
        freeze.freeze { _, complete -> copies += complete }
        assertFalse(stillCurrent())
        copies[0]("old host")
        copies[0](null)
        assertNull(freeze.frame)
        assertTrue(freeze.active)
        copies[1]("new host")
        assertEquals("new host", freeze.frame)
        assertFalse("failed" in events)
    }

    @Test
    fun failedCopyUnblocksInputAndAllowsRetry() {
        freeze.freeze { _, complete -> complete(null) }
        assertFalse(freeze.active)
        assertEquals(listOf("release false", "copying", "live", "failed"), events)
        freeze.freeze { _, complete -> complete("retry") }
        assertEquals("retry", freeze.frame)
    }
}
