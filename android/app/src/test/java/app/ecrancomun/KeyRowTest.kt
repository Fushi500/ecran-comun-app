package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyRowTest {
    @Test
    fun rowShowsWithKeyboardPinOrAStickyModifier() {
        assertFalse(KeyRow.visible(keyboard = false, pinned = false, sticky = 0))
        assertTrue(KeyRow.visible(keyboard = true, pinned = false, sticky = 0))
        assertTrue(KeyRow.visible(keyboard = false, pinned = true, sticky = 0))
        assertTrue(KeyRow.visible(keyboard = false, pinned = false, sticky = KeyMap.MOD_ALT))
    }

    @Test
    fun macHostsGetCmdAndNoPcOnlyKeys() {
        assertEquals("Cmd", KeyRow.modifiers(mac = true).last().first)
        assertEquals("Win", KeyRow.modifiers(mac = false).last().first)
        val mac = KeyRow.moreKeys(mac = true).map { it.label }
        val pc = KeyRow.moreKeys(mac = false).map { it.label }
        assertFalse("PrtScr" in mac)
        assertTrue(listOf("PrtScr", "ScrLk", "Pause", "Menu").all { it in pc })
        val copy = KeyRow.moreKeys(mac = true).first { it.label == "Cmd+C" }
        assertEquals(KeyMap.MOD_META, copy.mods)
        assertEquals(KeyMap.MOD_CTRL, KeyRow.moreKeys(mac = false).first { it.label == "Ctrl+C" }.mods)
        assertEquals(listOf("Esc", "Tab", "←", "↑", "↓", "→", "Enter"), pc.take(7))
        assertEquals(KeyRow.Key("Win+L", KeyMap.VK_L, KeyMap.MOD_META), KeyRow.lockKeys(mac = false))
        assertTrue(KeyRow.looksLikeMac("Alex's MacBook Pro"))
        assertFalse(KeyRow.looksLikeMac("workstation"))
    }

    @Test
    fun functionKeysAreF1ToF12() {
        val keys = KeyRow.functionKeys()
        assertEquals(12, keys.size)
        assertEquals(0x70, keys.first().vk)
        assertEquals(0x7B, keys.last().vk)
    }

    @Test
    fun keyRowKeysWithStickyModifiersStayOn() {
        val events = mutableListOf<String>()
        val bridge = KeyboardBridge(object : KeySink {
            override fun key(vk: Int, down: Boolean, modifiers: Int) {
                events += "%s 0x%02X".format(if (down) "down" else "up", vk)
            }

            override fun text(text: String) {}
        })
        bridge.toggleSticky(KeyMap.MOD_ALT)
        val tab = KeyRow.moreKeys(mac = false).first { it.label == "Tab" }
        bridge.tap(tab.vk, tab.mods)
        bridge.tap(tab.vk, tab.mods)
        assertEquals(
            listOf("down 0x12", "down 0x09", "up 0x09", "up 0x12", "down 0x12", "down 0x09", "up 0x09", "up 0x12"),
            events,
        )
        assertEquals(KeyMap.MOD_ALT, bridge.sticky)
    }

    @Test
    fun streamLimitsFromTheQualityFpsAndResolutionChoices() {
        val defaults = ViewerSettings()
        assertEquals(StreamLimits(2560, 1600, 8_000, 120), defaults.limits(2560, 1600, 120))
        val best = ViewerSettings(quality = Quality.BEST, fpsCap = FpsCap.FPS_30, resolution = Resolution.NATIVE)
        assertEquals(StreamLimits(0, 0, 0, 30), best.limits(2560, 1600, 60))
        val low = ViewerSettings(quality = Quality.LOW, fpsCap = FpsCap.FPS_60, resolution = Resolution.P720)
        assertEquals(StreamLimits(1280, 720, 3_000, 50), low.limits(2560, 1600, 50))
        assertEquals(1920, ViewerSettings(resolution = Resolution.P1080).limits(800, 480, 60).maxWidth)
    }
}
