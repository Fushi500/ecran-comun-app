package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ExtenderTest {
    @Test
    fun presetsOnThe2560x1600Tablet() {
        assertEquals(1600 to 1000, Extender.size(2560, 1600, ExtenderPreset.COMFORTABLE))
        assertEquals(1280 to 800, Extender.size(2560, 1600, ExtenderPreset.LARGE))
        assertEquals(2560 to 1600, Extender.size(2560, 1600, ExtenderPreset.NATIVE))
        // Portrait: the same sizes turned.
        assertEquals(1000 to 1600, Extender.size(1600, 2560, ExtenderPreset.COMFORTABLE))
    }

    @Test
    fun presetsOnA2400x1080PhoneKeepTheAspectAndTheMinimum() {
        assertEquals(1500 to 676, Extender.size(2400, 1080, ExtenderPreset.COMFORTABLE)) // 675 rounds to even
        // 1200x540 is below the 640 minimum: scaled up as a whole, aspect kept.
        assertEquals(1422 to 640, Extender.size(2400, 1080, ExtenderPreset.LARGE))
        assertEquals(2400 to 1080, Extender.size(2400, 1080, ExtenderPreset.NATIVE))
    }

    @Test
    fun sizesAreEvenAndClamped() {
        for (preset in ExtenderPreset.entries) {
            for ((w, h) in listOf(2560 to 1600, 2400 to 1080, 1081 to 721, 801 to 1333, 12000 to 9000, 300 to 200)) {
                val (sw, sh) = Extender.size(w, h, preset)
                assertTrue("$w x $h $preset -> $sw", sw % 2 == 0 && sh % 2 == 0)
                assertTrue(sw in Extender.MIN_SIDE..Extender.MAX_SIDE && sh in Extender.MIN_SIDE..Extender.MAX_SIDE)
            }
        }
        // Too large: scaled down as a whole to fit 8192.
        assertEquals(8192 to 6144, Extender.size(12000, 9000, ExtenderPreset.NATIVE))
    }

    @Test
    fun refusalsAreClassified() {
        assertEquals(Extender.Refusal.IN_USE, Extender.classify("display is streamed to another device"))
        assertEquals(Extender.Refusal.RETRY, Extender.classify("the previous extender screen is still being removed"))
        assertEquals(Extender.Refusal.RETRY, Extender.classify("display is still starting"))
        assertEquals(Extender.Refusal.OTHER, Extender.classify("no such display"))
        assertEquals(ExtenderPreset.LARGE, ExtenderPreset.parse("large"))
        assertEquals(null, ExtenderPreset.parse("huge"))
    }
}
