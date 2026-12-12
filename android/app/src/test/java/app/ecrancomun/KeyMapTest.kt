package app.ecrancomun

import android.view.KeyEvent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyMapTest {
    private val events = mutableListOf<String>()
    private val stickyChanges = mutableListOf<Int>()
    private val bridge = KeyboardBridge(
        object : KeySink {
            override fun key(vk: Int, down: Boolean, modifiers: Int) {
                events += "%s 0x%02X m%d".format(if (down) "down" else "up", vk, modifiers)
            }

            override fun text(text: String) {
                events += "text $text"
            }
        },
    ) { stickyChanges += it }

    @Test
    fun mapsCommonKeysToWindowsVirtualKeys() {
        assertEquals(0x41, KeyMap.vk(KeyEvent.KEYCODE_A))
        assertEquals(0x5A, KeyMap.vk(KeyEvent.KEYCODE_Z))
        assertEquals(0x30, KeyMap.vk(KeyEvent.KEYCODE_0))
        assertEquals(0x39, KeyMap.vk(KeyEvent.KEYCODE_9))
        assertEquals(0x70, KeyMap.vk(KeyEvent.KEYCODE_F1))
        assertEquals(0x7B, KeyMap.vk(KeyEvent.KEYCODE_F12))
        assertEquals(0x0D, KeyMap.vk(KeyEvent.KEYCODE_ENTER))
        assertEquals(0x08, KeyMap.vk(KeyEvent.KEYCODE_DEL))
        assertEquals(0x2E, KeyMap.vk(KeyEvent.KEYCODE_FORWARD_DEL))
        assertEquals(0x09, KeyMap.vk(KeyEvent.KEYCODE_TAB))
        assertEquals(0x1B, KeyMap.vk(KeyEvent.KEYCODE_ESCAPE))
        assertEquals(0x25, KeyMap.vk(KeyEvent.KEYCODE_DPAD_LEFT))
        assertEquals(0x28, KeyMap.vk(KeyEvent.KEYCODE_DPAD_DOWN))
        assertEquals(0x24, KeyMap.vk(KeyEvent.KEYCODE_MOVE_HOME))
        assertEquals(0x22, KeyMap.vk(KeyEvent.KEYCODE_PAGE_DOWN))
        assertEquals(0x11, KeyMap.vk(KeyEvent.KEYCODE_CTRL_RIGHT))
        assertEquals(0x5B, KeyMap.vk(KeyEvent.KEYCODE_META_LEFT))
        assertEquals(0xBA, KeyMap.vk(KeyEvent.KEYCODE_SEMICOLON))
        assertEquals(0xDE, KeyMap.vk(KeyEvent.KEYCODE_APOSTROPHE))
        assertNull(KeyMap.vk(KeyEvent.KEYCODE_VOLUME_UP))
        assertNull(KeyMap.vk(KeyEvent.KEYCODE_BACK))
    }

    @Test
    fun metaStateBecomesProtocolModifierBits() {
        val meta = KeyEvent.META_CTRL_ON or KeyEvent.META_SHIFT_ON
        assertEquals(KeyMap.MOD_CTRL or KeyMap.MOD_SHIFT, KeyMap.modifierBits(meta))
        assertEquals(0, KeyMap.modifierBits(0))
    }

    @Test
    fun stickyCtrlStaysOnUntilTappedOff() {
        bridge.toggleSticky(KeyMap.MOD_CTRL)
        bridge.commitText("c")
        assertEquals(listOf("down 0x11 m2", "down 0x43 m2", "up 0x43 m2", "up 0x11 m0"), events)
        assertEquals(KeyMap.MOD_CTRL, bridge.sticky)
        // Still on: the next letter is Ctrl+V.
        events.clear()
        bridge.commitText("v")
        assertEquals(listOf("down 0x11 m2", "down 0x56 m2", "up 0x56 m2", "up 0x11 m0"), events)
        // Tapped off: plain text again.
        bridge.toggleSticky(KeyMap.MOD_CTRL)
        events.clear()
        bridge.commitText("c")
        assertEquals(listOf("text c"), events)
        assertEquals(listOf(KeyMap.MOD_CTRL, 0), stickyChanges)
    }

    @Test
    fun stickyModifiersApplyToKeyRowKeysAndMultiCharTextStaysText() {
        bridge.toggleSticky(KeyMap.MOD_SHIFT)
        bridge.tap(KeyMap.VK_F1 + 4) // F5
        bridge.tap(KeyMap.VK_TAB)
        assertEquals(
            listOf(
                "down 0x10 m1", "down 0x74 m1", "up 0x74 m1", "up 0x10 m0",
                "down 0x10 m1", "down 0x09 m1", "up 0x09 m1", "up 0x10 m0",
            ),
            events,
        )
        events.clear()
        bridge.commitText("hello")
        assertEquals(listOf("text hello"), events)
        assertEquals(KeyMap.MOD_SHIFT, bridge.sticky)
    }

    @Test
    fun aComboOnTopOfStickyModifiersPressesBoth() {
        // Cmd+C on a Mac host while Shift is sticky: Shift and Win/Cmd around C.
        bridge.toggleSticky(KeyMap.MOD_SHIFT)
        bridge.tap(KeyMap.VK_C, KeyMap.MOD_META)
        assertEquals(
            listOf("down 0x10 m1", "down 0x5B m9", "down 0x43 m9", "up 0x43 m9", "up 0x5B m1", "up 0x10 m0"),
            events,
        )
    }

    @Test
    fun stickyCtrlAltWithAnArrowPressesBothInOrder() {
        bridge.toggleSticky(KeyMap.MOD_CTRL)
        bridge.toggleSticky(KeyMap.MOD_ALT)
        bridge.tap(KeyMap.VK_LEFT)
        assertEquals(
            listOf("down 0x11 m2", "down 0x12 m6", "down 0x25 m6", "up 0x25 m6", "up 0x12 m2", "up 0x11 m0"),
            events,
        )
    }

    @Test
    fun hardwareKeysPassThroughAndStickyComboSwallowsTheKeyUp() {
        assertTrue(bridge.keyEvent(KeyEvent.KEYCODE_A, true, KeyEvent.META_SHIFT_ON))
        assertTrue(bridge.keyEvent(KeyEvent.KEYCODE_A, false, KeyEvent.META_SHIFT_ON))
        assertEquals(listOf("down 0x41 m1", "up 0x41 m1"), events)
        assertFalse(bridge.keyEvent(KeyEvent.KEYCODE_VOLUME_UP, true, 0))

        events.clear()
        bridge.toggleSticky(KeyMap.MOD_META)
        bridge.keyEvent(KeyEvent.KEYCODE_D, true, 0)
        bridge.keyEvent(KeyEvent.KEYCODE_D, false, 0)
        assertEquals(listOf("down 0x5B m8", "down 0x44 m8", "up 0x44 m8", "up 0x5B m0"), events)
    }

    @Test
    fun newlineIsEnterAndBackspaceRepeats() {
        bridge.commitText("hi")
        bridge.commitText("\n")
        bridge.backspace(2)
        assertEquals(
            listOf("text hi", "down 0x0D m0", "up 0x0D m0", "down 0x08 m0", "up 0x08 m0", "down 0x08 m0", "up 0x08 m0"),
            events,
        )
    }

    @Test
    fun stickyComboWithHardwareAutoRepeatLeavesNothingHeld() {
        bridge.toggleSticky(KeyMap.MOD_CTRL)
        bridge.keyEvent(KeyEvent.KEYCODE_C, true, 0)
        bridge.keyEvent(KeyEvent.KEYCODE_C, true, 0) // auto-repeat
        bridge.keyEvent(KeyEvent.KEYCODE_C, true, 0)
        bridge.keyEvent(KeyEvent.KEYCODE_C, false, 0)
        assertEquals(listOf("down 0x11 m2", "down 0x43 m2", "up 0x43 m2", "up 0x11 m0"), events)
        // With Ctrl tapped off the key works normally again.
        bridge.toggleSticky(KeyMap.MOD_CTRL)
        events.clear()
        bridge.keyEvent(KeyEvent.KEYCODE_C, true, 0)
        bridge.keyEvent(KeyEvent.KEYCODE_C, false, 0)
        assertEquals(listOf("down 0x43 m0", "up 0x43 m0"), events)
    }

    @Test
    fun releaseAllSendsUpForEveryHeldHardwareKey() {
        bridge.keyEvent(KeyEvent.KEYCODE_SHIFT_LEFT, true, KeyEvent.META_SHIFT_ON)
        bridge.keyEvent(KeyEvent.KEYCODE_A, true, KeyEvent.META_SHIFT_ON)
        bridge.keyEvent(KeyEvent.KEYCODE_B, true, 0)
        bridge.keyEvent(KeyEvent.KEYCODE_B, false, 0)
        events.clear()
        bridge.releaseAll()
        bridge.releaseAll()
        assertEquals(listOf("up 0x41 m1", "up 0x10 m1"), events)
    }

    @Test
    fun aReconnectCannotCarryStickyShortcutsToTheNewPicture() {
        bridge.keyEvent(KeyEvent.KEYCODE_SHIFT_LEFT, true, KeyEvent.META_SHIFT_ON)
        bridge.toggleSticky(KeyMap.MOD_CTRL)
        events.clear()
        bridge.releaseAll()
        bridge.releaseAll()
        bridge.commitText("a")
        assertEquals(listOf("up 0x10 m1", "text a"), events)
        assertEquals(listOf(KeyMap.MOD_CTRL, 0), stickyChanges)
    }
}
