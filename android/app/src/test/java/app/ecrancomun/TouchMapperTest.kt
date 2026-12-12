package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/**
 * One test per row of the gesture tables in docs/android-viewer-ux.md. Density 1, so the
 * thresholds are touch slop 18, pan slop 36, double-tap slop 100 px, long press 500 ms,
 * double-tap window 300 ms, one wheel notch per 4 px of three-finger travel.
 *
 * The view is 3000x1000 and the host 1000x500: fit scale 2, picture at x 500..2500.
 */
class TouchMapperTest {
    private val events = mutableListOf<String>()
    private val sink = object : MouseSink {
        override fun move(x: Int, y: Int) {
            events += "move $x,$y"
        }

        override fun button(button: Int, pressed: Boolean) {
            events += if (pressed) "down $button" else "up $button"
        }

        override fun scroll(amount: Int, horizontal: Boolean) {
            events += if (horizontal) "hscroll $amount" else "vscroll $amount"
        }
    }
    private val canvas = CanvasModel()
    private var canvasChanges = 0
    private lateinit var mapper: TouchMapper

    @Before
    fun setUp() {
        canvas.setView(3000f, 1000f)
        canvas.setHost(1000, 500)
        canvas.reset()
        mapper = TouchMapper(sink, canvas, GestureConfig(1f)) { canvasChanges++ }
    }

    private fun mouseMode() {
        mapper.mouseMode = true
        mapper.setCursor(500f, 250f)
    }

    private fun scrolls() = events.filter { it.startsWith("vscroll ") }.map { it.removePrefix("vscroll ").toInt() }

    // Touch mode

    @Test
    fun touchTapMovesThereAndClicksAfterTheDoubleTapWindow() {
        mapper.onDown(700f, 300f, 0)
        mapper.onUp(701f, 301f, 80)
        assertEquals(listOf("move 100,150"), events)
        assertEquals(380L, mapper.nextDeadline())
        mapper.tick(379)
        assertEquals(listOf("move 100,150"), events)
        mapper.tick(380)
        assertEquals(listOf("move 100,150", "down 1", "up 1"), events)
        assertNull(mapper.nextDeadline())
    }

    @Test
    fun touchDoubleTapIsOneDoubleClickAtTheFirstTapsPoint() {
        mapper.onDown(700f, 300f, 0)
        mapper.onUp(700f, 300f, 60)
        mapper.onDown(740f, 330f, 200)
        mapper.onUp(740f, 330f, 260)
        mapper.tick(2_000)
        assertEquals(listOf("move 100,150", "down 1", "up 1", "down 1", "up 1"), events)
    }

    @Test
    fun touchSecondTapTooFarAwayIsTwoSingleTaps() {
        mapper.onDown(700f, 300f, 0)
        mapper.onUp(700f, 300f, 60)
        mapper.onDown(900f, 300f, 200) // 200 px away: past the 100 px double-tap slop
        mapper.onUp(900f, 300f, 260)
        mapper.tick(560)
        assertEquals(listOf("move 100,150", "down 1", "up 1", "move 200,150", "down 1", "up 1"), events)
    }

    @Test
    fun touchLongPressRightClicksAtThePoint() {
        mapper.onDown(700f, 300f, 0)
        mapper.onMove(705f, 303f, 705f, 303f, 0f, 200) // inside the touch slop
        mapper.tick(499)
        assertEquals(listOf("move 100,150"), events)
        mapper.tick(500)
        mapper.onMove(800f, 300f, 800f, 300f, 0f, 600) // moving afterwards does nothing
        mapper.onUp(800f, 300f, 700)
        mapper.tick(2_000)
        assertEquals(listOf("move 100,150", "move 100,150", "down 3", "up 3"), events)
    }

    @Test
    fun touchOneFingerDragIsALeftDragFromTheTouchPoint() {
        mapper.onDown(600f, 100f, 0)
        mapper.onMove(620f, 100f, 620f, 100f, 0f, 30) // past the touch slop, not the pan slop
        mapper.onMove(640f, 100f, 640f, 100f, 0f, 50) // past the 36 px pan slop
        mapper.onMove(700f, 200f, 700f, 200f, 0f, 80)
        mapper.onUp(720f, 200f, 100)
        mapper.tick(2_000)
        assertEquals(
            listOf("move 50,50", "move 50,50", "down 1", "move 70,50", "move 100,100", "move 110,100", "up 1"),
            events,
        )
    }

    @Test
    fun touchTwoFingerTapDoesNothing() {
        mapper.onDown(700f, 300f, 0)
        mapper.onPointerDown(2, 750f, 300f, 50f)
        mapper.onPointerUp(1, 700f, 300f, 0f)
        mapper.onUp(700f, 300f, 120)
        mapper.tick(2_000)
        assertEquals(listOf("move 100,150"), events)
    }

    @Test
    fun touchTwoFingerDragPansTheCanvas() {
        mapper.onDown(1000f, 200f, 0)
        mapper.onPointerDown(2, 1050f, 200f, 50f)
        mapper.onMove(1000f, 260f, 1050f, 260f, 50f, 50) // 60 px: past the pan slop, accepted
        mapper.onMove(1000f, 300f, 1050f, 300f, 50f, 80) // pans 40 px down
        mapper.onUp(1000f, 300f, 200)
        assertEquals(40f, canvas.y, 0.001f)
        assertEquals(500f, canvas.x, 0.001f)
        assertEquals(listOf("move 250,100"), events)
        assertTrue(canvasChanges > 0)
    }

    @Test
    fun touchPinchZoomsAroundTheFocalPointUpToTheLimit() {
        mapper.onDown(1450f, 500f, 0)
        mapper.onPointerDown(2, 1500f, 500f, 100f)
        mapper.onMove(1400f, 500f, 1500f, 500f, 150f, 40) // span +50: past the scale slop, accepted
        mapper.onMove(1300f, 500f, 1500f, 500f, 300f, 80) // span doubles: scale 2 -> 4, clamped to 3
        assertEquals(3f, canvas.scale, 0.001f)
        // The host point under the focal point (500, 250) stays there.
        assertEquals(0f, canvas.x, 0.001f)
        assertEquals(-250f, canvas.y, 0.001f)
    }

    @Test
    fun threeFingerVerticalDragTurnsTheWheelOneNotchPerFourPixels() {
        mapper.onDown(1000f, 200f, 0)
        mapper.onPointerDown(2, 1025f, 200f, 25f)
        mapper.onPointerDown(3, 1050f, 200f, 40f)
        mapper.onMove(1000f, 240f, 1050f, 240f, 40f, 50) // accepted as three-finger drag
        mapper.onMove(1000f, 243f, 1050f, 243f, 40f, 60) // 0.75 of a step
        mapper.onMove(1000f, 246f, 1050f, 246f, 40f, 70) // 1.5: one notch up, restart
        mapper.onMove(1000f, 256f, 1050f, 256f, 40f, 80) // 2.5: one notch up
        mapper.onMove(1000f, 246f, 1050f, 246f, 40f, 90) // -2.5: one notch down
        mapper.onUp(1000f, 246f, 200)
        assertEquals(listOf(120, 120, -120), scrolls())
        assertTrue(events.none { it.startsWith("down") })
    }

    @Test
    fun lockedCanvasIgnoresPanAndPinch() {
        canvas.locked = true
        mapper.onDown(1000f, 200f, 0)
        mapper.onPointerDown(2, 1050f, 200f, 50f)
        mapper.onMove(1000f, 260f, 1050f, 260f, 120f, 50)
        mapper.onMove(1000f, 300f, 1050f, 300f, 200f, 80)
        assertEquals(2f, canvas.scale, 0.001f)
        assertEquals(500f, canvas.x, 0.001f)
        assertEquals(0f, canvas.y, 0.001f)
    }

    @Test
    fun touchTapOutsideThePictureDoesNothing() {
        mapper.onDown(100f, 300f, 0)
        mapper.onUp(100f, 300f, 50)
        mapper.tick(2_000)
        assertTrue(events.isEmpty())
    }

    // Mouse mode

    @Test
    fun mouseTapClicksAtTheCursorWithoutMoving() {
        mouseMode()
        mapper.onDown(2000f, 800f, 0)
        mapper.onUp(2000f, 800f, 70)
        mapper.tick(370)
        assertEquals(listOf("down 1", "up 1"), events)
    }

    @Test
    fun mouseDoubleTapIsTwoClicksAtTheCursor() {
        mouseMode()
        mapper.onDown(2000f, 800f, 0)
        mapper.onUp(2000f, 800f, 60)
        mapper.onDown(2010f, 800f, 200)
        mapper.onUp(2010f, 800f, 250)
        mapper.tick(2_000)
        assertEquals(listOf("down 1", "up 1", "down 1", "up 1"), events)
    }

    @Test
    fun mouseOneFingerDragMovesTheCursorRelatively() {
        mouseMode()
        mapper.onDown(1000f, 500f, 0)
        mapper.onMove(1020f, 500f, 1020f, 500f, 0f, 20)
        mapper.onMove(1040f, 500f, 1040f, 500f, 0f, 40) // pan starts here
        mapper.onMove(1060f, 520f, 1060f, 520f, 0f, 60) // 20 view px = 10 host px at scale 2
        mapper.onUp(1060f, 520f, 80)
        mapper.tick(2_000)
        assertEquals(listOf("move 510,260"), events)
    }

    @Test
    fun mouseDoubleTapAndMoveIsALeftDrag() {
        mouseMode()
        mapper.onDown(1000f, 500f, 0)
        mapper.onUp(1000f, 500f, 60)
        mapper.onDown(1000f, 500f, 200)
        mapper.onMove(1030f, 500f, 1030f, 500f, 0f, 250)
        mapper.onMove(1050f, 500f, 1050f, 500f, 0f, 270)
        mapper.onUp(1050f, 500f, 300)
        mapper.tick(2_000)
        assertEquals(listOf("down 1", "move 515,250", "move 525,250", "up 1"), events)
    }

    @Test
    fun mouseLongPressRightClicksAtTheCursor() {
        mouseMode()
        mapper.onDown(2000f, 800f, 0)
        mapper.tick(500)
        mapper.onUp(2000f, 800f, 600)
        assertEquals(listOf("down 3", "up 3"), events)
    }

    @Test
    fun mouseTwoFingerTapRightClicks() {
        mouseMode()
        mapper.onDown(1000f, 500f, 0)
        mapper.onPointerDown(2, 1050f, 500f, 50f)
        mapper.onPointerUp(1, 1000f, 500f, 0f)
        mapper.onUp(1000f, 500f, 150)
        mapper.tick(2_000)
        assertEquals(listOf("down 3", "up 3"), events)
    }

    @Test
    fun mouseTwoFingerDragPinchAndThreeFingersWorkAsInTouchMode() {
        mouseMode()
        mapper.onDown(1000f, 200f, 0)
        mapper.onPointerDown(2, 1050f, 200f, 50f)
        mapper.onMove(1000f, 260f, 1050f, 260f, 50f, 50)
        mapper.onMove(1000f, 300f, 1050f, 300f, 50f, 80)
        mapper.onUp(1000f, 300f, 200)
        assertEquals(40f, canvas.y, 0.001f)
        mapper.onDown(1000f, 200f, 1_000)
        mapper.onPointerDown(2, 1025f, 200f, 25f)
        mapper.onPointerDown(3, 1050f, 200f, 40f)
        mapper.onMove(1000f, 240f, 1050f, 240f, 40f, 1_050)
        mapper.onMove(1000f, 230f, 1050f, 230f, 40f, 1_060)
        mapper.onUp(1000f, 230f, 1_100)
        assertEquals(listOf(-120), scrolls())
    }

    @Test
    fun mouseModeCanvasFollowsTheCursorWhenZoomed() {
        mouseMode()
        canvas.zoomBy(1.5f, 1500f, 500f) // scale 3: x 0, y -250, visible host y 83..417
        mapper.onDown(1500f, 500f, 0)
        mapper.onMove(1500f, 520f, 1500f, 520f, 0f, 20)
        mapper.onMove(1500f, 540f, 1500f, 540f, 0f, 40) // pan starts
        mapper.onMove(1500f, 570f, 1500f, 570f, 0f, 60) // 30 view px = 10 host px down
        // The cursor passed the middle (250) and there is picture below: the canvas moves up.
        assertEquals(listOf("move 500,260"), events)
        assertEquals(-280f, canvas.y, 0.001f)
    }

    @Test
    fun mouseModeCursorStopsAtTheVisibleEdgeWhenThereIsNothingToFollow() {
        mouseMode()
        mapper.setCursor(990f, 250f)
        mapper.onDown(1500f, 500f, 0)
        mapper.onMove(1540f, 500f, 1540f, 500f, 0f, 20) // pan starts
        mapper.onMove(1600f, 500f, 1600f, 500f, 0f, 40) // 30 host px right, picture ends at 999
        assertEquals(listOf("move 999,250"), events)
        assertEquals(500f, canvas.x, 0.001f)
    }

    @Test
    fun mouseModeRecentersACursorThatIsOffScreen() {
        mouseMode()
        canvas.zoomBy(1.5f, 1500f, 500f) // visible host y 83..417
        mapper.setCursor(500f, 10f)
        mapper.onDown(1500f, 500f, 0)
        mapper.onMove(1500f, 540f, 1500f, 540f, 0f, 20) // pan starts: recenter first
        assertEquals(listOf("move 500,250"), events)
    }

    @Test
    fun aSecondTapAfterTheWindowIsASingleTapEvenIfTheTimerIsLate() {
        mapper.onDown(700f, 300f, 0)
        mapper.onUp(700f, 300f, 60) // single tap due at 360
        // The timer has not run yet, but the second tap comes after the window.
        mapper.onDown(705f, 300f, 400)
        mapper.onUp(705f, 300f, 450)
        mapper.tick(750)
        assertEquals(
            listOf("move 100,150", "down 1", "up 1", "move 102,150", "down 1", "up 1"),
            events,
        )
    }
}
