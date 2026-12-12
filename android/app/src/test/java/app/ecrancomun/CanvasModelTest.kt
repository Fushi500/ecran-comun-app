package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

class CanvasModelTest {
    private val canvas = CanvasModel()

    @Before
    fun setUp() {
        // A 1000x500 host in a 3000x1000 view.
        canvas.setView(3000f, 1000f)
        canvas.setHost(1000, 500)
        canvas.reset()
    }

    @Test
    fun adaptiveFitsAndCenters() {
        assertEquals(2f, canvas.scale, 0.0001f)
        assertEquals(500f, canvas.x, 0.0001f)
        assertEquals(0f, canvas.y, 0.0001f)
    }

    @Test
    fun originalAndCustomScaleModes() {
        canvas.scaleMode = ScaleMode.ORIGINAL
        canvas.reset()
        assertEquals(1f, canvas.scale, 0.0001f)
        assertEquals(1000f, canvas.x, 0.0001f)
        assertEquals(250f, canvas.y, 0.0001f)
        canvas.scaleMode = ScaleMode.CUSTOM
        canvas.customPercent = 50
        canvas.reset()
        assertEquals(0.5f, canvas.scale, 0.0001f)
        canvas.customPercent = 2 // clamped to 5 %
        assertEquals(5, canvas.customPercent)
        canvas.customPercent = 5000 // clamped to 1000 %
        assertEquals(1000, canvas.customPercent)
    }

    @Test
    fun zoomIsClampedBetweenFitOverOnePointFiveAndTheFillOrOnePointFive() {
        assertEquals(2f / 1.5f, canvas.minScale, 0.0001f)
        assertEquals(3f, canvas.maxScale, 0.0001f) // fill: 3000/1000
        canvas.zoomBy(0.1f, 1500f, 500f)
        assertEquals(2f / 1.5f, canvas.scale, 0.0001f)
        canvas.zoomBy(100f, 1500f, 500f)
        assertEquals(3f, canvas.scale, 0.0001f)
        // A host smaller than the view on both axes still allows 1.5x.
        canvas.setHost(100, 50)
        assertEquals(30f, canvas.maxScale, 0.0001f)
        canvas.setView(100f, 50f)
        assertEquals(1.5f, canvas.maxScale, 0.0001f)
    }

    @Test
    fun zoomKeepsTheHostPointUnderTheFocalPoint() {
        for ((ratio, fx, fy) in listOf(Triple(1.25f, 1234f, 567f), Triple(0.8f, 600f, 90f), Triple(1.1f, 2999f, 1f))) {
            canvas.reset()
            val hx = canvas.hostX(fx)
            val hy = canvas.hostY(fy)
            canvas.zoomBy(ratio, fx, fy)
            assertEquals(2f * ratio, canvas.scale, 0.0001f)
            assertEquals(hx, canvas.hostX(fx), 0.01f)
            assertEquals(hy, canvas.hostY(fy), 0.01f)
        }
    }

    @Test
    fun touchToHostPixelsAtSeveralZoomsAndPans() {
        // Fit: the view point (700, 300) is host (100, 150).
        assertEquals(100f, canvas.hostX(700f), 0.001f)
        assertEquals(150f, canvas.hostY(300f), 0.001f)
        // Panned by (100, -50) at scale 2.
        canvas.panBy(100f, -50f)
        assertEquals(50f, canvas.hostX(700f), 0.001f)
        assertEquals(175f, canvas.hostY(300f), 0.001f)
        // Zoomed to 3 around (1500, 500), then panned left 300.
        canvas.reset()
        canvas.zoomBy(1.5f, 1500f, 500f)
        canvas.panBy(-300f, 0f)
        assertEquals(600f, canvas.hostX(1500f), 0.001f)
        assertEquals(250f, canvas.hostY(500f), 0.001f)
        // The inverse holds everywhere.
        for (v in listOf(0f, 333f, 1500f, 2999f)) {
            assertEquals(v, canvas.viewX(canvas.hostX(v)), 0.001f)
            assertEquals(v / 3, canvas.viewY(canvas.hostY(v / 3)), 0.001f)
        }
    }

    @Test
    fun pictureBoundsAndVisibleRect() {
        assertTrue(canvas.inPicture(500f, 0f))
        assertTrue(canvas.inPicture(2499f, 999f))
        assertFalse(canvas.inPicture(499f, 500f))
        assertFalse(canvas.inPicture(2500f, 500f))
        assertEquals(-250f, canvas.visibleLeft, 0.001f)
        assertEquals(1250f, canvas.visibleRight, 0.001f)
        assertEquals(0f, canvas.visibleTop, 0.001f)
        assertEquals(500f, canvas.visibleBottom, 0.001f)
    }

    @Test
    fun centerOnACursorStaysInsideThePicture() {
        canvas.zoomBy(1.5f, 1500f, 500f) // scale 3: 3000x1500 picture
        canvas.centerOn(900f, 450f)
        assertEquals(0f, canvas.x, 0.001f) // as wide as the view: centered, not moved
        assertEquals(-500f, canvas.y, 0.001f) // clamped at the bottom edge
        canvas.centerOn(250f, 200f)
        assertEquals(-100f, canvas.y, 0.001f) // 500 - 200 * 3
        canvas.centerOn(250f, 100f)
        assertEquals(0f, canvas.y, 0.001f) // clamped at the top edge
    }

    @Test
    fun aCustomScaleOutsideThePinchRangeDoesNotSnapBack() {
        canvas.scaleMode = ScaleMode.CUSTOM
        canvas.customPercent = 1000
        canvas.reset()
        assertEquals(10f, canvas.scale, 0.0001f) // above the 3x pinch limit
        canvas.zoomBy(1f, 1500f, 500f) // a two-finger pan reports ratio 1
        assertEquals(10f, canvas.scale, 0.0001f)
        canvas.zoomBy(2f, 1500f, 500f) // cannot pass the custom scale either
        assertEquals(10f, canvas.scale, 0.0001f)
        canvas.zoomBy(0.5f, 1500f, 500f)
        assertEquals(5f, canvas.scale, 0.0001f)

        canvas.customPercent = 5
        canvas.reset()
        canvas.zoomBy(1f, 1500f, 500f)
        assertEquals(0.05f, canvas.scale, 0.0001f) // below fit / 1.5
    }

    @Test
    fun fillCoversA16by10ScreenWithA16by9HostCroppedEvenly() {
        canvas.setView(2560f, 1600f)
        canvas.setHost(1920, 1080)
        canvas.scaleMode = ScaleMode.FILL
        canvas.reset()
        val s = 1600f / 1080f
        assertEquals(s, canvas.scale, 0.0001f)
        // Full height covered, the width overflows and is cropped equally on both sides.
        assertEquals(0f, canvas.y, 0.001f)
        assertEquals(1600f, canvas.viewY(1080f), 0.01f)
        assertTrue(1920 * canvas.scale >= 2560f)
        assertEquals(-canvas.x, canvas.viewX(1920f) - 2560f, 0.01f)
        assertEquals(96f, canvas.visibleLeft, 0.01f)
        assertEquals(1824f, canvas.visibleRight, 0.01f)
        // Touch at the screen corners lands inside the host.
        assertTrue(canvas.inPicture(0f, 0f))
        assertTrue(canvas.inPicture(2559f, 1599f))
        assertEquals(96f, canvas.hostX(0f), 0.01f)
        assertEquals(0f, canvas.hostY(0f), 0.01f)
        assertEquals(1823.3f, canvas.hostX(2559f), 0.05f)
        assertEquals(1079.3f, canvas.hostY(1599f), 0.05f)
        // Panning reaches the cropped edge, and the pinch range includes the fill scale.
        canvas.panBy(-canvas.x, 0f)
        assertEquals(0f, canvas.hostX(0f), 0.01f)
        assertTrue(canvas.maxScale >= s)
        canvas.zoomBy(1f, 1280f, 800f)
        assertEquals(s, canvas.scale, 0.0001f)
    }
}
