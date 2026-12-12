package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Test

class MouseOutputTest {
    private val events = mutableListOf<String>()
    private var swap = false
    private var reverse = false
    private val output = MouseOutput(
        object : MouseSink {
            override fun move(x: Int, y: Int) {
                events += "move $x,$y"
            }

            override fun button(button: Int, pressed: Boolean) {
                events += if (pressed) "down $button" else "up $button"
            }

            override fun scroll(amount: Int, horizontal: Boolean) {
                events += "scroll $amount"
            }
        },
        { swap },
        { reverse },
    )

    @Test
    fun releaseGoesToTheButtonThePressWentToEvenAfterASwapToggle() {
        swap = true
        output.button(1, true) // swapped: right
        swap = false
        output.button(1, false) // must release right, not left
        output.button(1, true)
        output.button(1, false)
        assertEquals(listOf("down 3", "up 3", "down 1", "up 1"), events)
    }

    @Test
    fun twoLogicalButtonsOnOneHostButtonReleaseItOnlyWhenBothAreUp() {
        output.button(1, true)
        swap = true
        output.button(3, true) // also host button 1
        output.button(1, false) // host button 1 is still held through logical 3
        assertEquals(listOf("down 1"), events)
        output.button(3, false)
        assertEquals(listOf("down 1", "up 1"), events)
    }

    @Test
    fun releaseAllLetsGoOfEverythingHeldOnce() {
        output.button(1, true)
        swap = true
        output.button(3, true) // swapped: left is already down on the host as button 1
        output.releaseAll()
        output.releaseAll()
        output.button(1, false) // nothing left to release
        assertEquals(listOf("down 1", "up 1"), events)
    }

    @Test
    fun repeatedPressesAndStrayReleasesAreIgnoredAndTheWheelCanReverse() {
        output.button(3, false)
        output.button(2, true)
        output.button(2, true)
        output.button(2, false)
        reverse = true
        output.scroll(120, false)
        assertEquals(listOf("down 2", "up 2", "scroll -120"), events)
    }
}
