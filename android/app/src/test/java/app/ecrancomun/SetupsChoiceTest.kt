package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class SetupsChoiceTest {
    private fun real(id: Int) = DisplayInfo(id, "Screen $id", 1920, 1080, 60, false)
    private fun virtual(id: Int) = DisplayInfo(id, "Virtual $id", 1920, 1080, 60, true)

    @Test
    fun aFasterScreenChoiceSkipsStaleWorkEvenIfTheHostIsTheSameAgain() {
        val changes = ScreenChanges()
        val firstA = changes.next()
        val b = changes.next()
        assertNull(changes.ifCurrent(firstA) { error("stale probe") })
        val backToA = changes.ifCurrent(b) { changes.next() }!!
        assertNull(changes.ifCurrent(b) { error("switch after a superseded probe") })
        assertEquals("A", changes.ifCurrent(backToA) { "A" })
        changes.next() // Close while this request is queued.
        assertNull(changes.ifCurrent(backToA) { error("open after close") })
    }

    @Test
    fun openingASavedLayoutUsesItsOwnHostModeAndPlaceAfterAOneOffExtend() {
        val saved = ScreenOpen("A", "mirror", 3)
        val oneOff = ScreenOpen("B", "extend", 2)
        assertEquals(saved, saved.withMatchingOrigin(oneOff))
        assertEquals(saved, saved.withMatchingOrigin(null))
    }

    @Test
    fun onlyAnExactSavedScreenKeepsTheRemoteNoFallbackRule() {
        val saved = ScreenOpen("A", "extend", 3)
        val remote = saved.copy(origin = Origin.REMOTE)
        assertEquals(remote, saved.withMatchingOrigin(remote))
        assertEquals(remote, saved.withMatchingOrigin(remote.copy(revision = 42L)))
        assertEquals(saved, saved.withMatchingOrigin(remote.copy(host = "B")))
        assertEquals(saved, saved.withMatchingOrigin(remote.copy(how = "mirror")))
        assertEquals(saved, saved.withMatchingOrigin(remote.copy(place = 2)))
    }

    @Test
    fun aSetupMirrorsTheRememberedDisplayOrTheFirst() {
        val displays = listOf(real(1), real(2))
        assertEquals(real(2), ModeChoice.pick(displays, 2))
        assertEquals(real(1), ModeChoice.pick(displays, 9))
        assertEquals(real(1), ModeChoice.pick(displays, null))
    }

    @Test
    fun extendTriesThePlacesDisplayFirstThenTheRestWrapping() {
        val v = listOf(virtual(16), virtual(17), virtual(18))
        assertEquals(v, ModeChoice.byPlace(v, 2))
        assertEquals(listOf(virtual(17), virtual(18), virtual(16)), ModeChoice.byPlace(v, 3))
        assertEquals(listOf(virtual(18), virtual(16), virtual(17)), ModeChoice.byPlace(v, 4))
        // A place past the list, or below 2, starts from the first.
        assertEquals(v, ModeChoice.byPlace(v, 7))
        assertEquals(v, ModeChoice.byPlace(v, 0))
        assertEquals(emptyList<DisplayInfo>(), ModeChoice.byPlace(emptyList(), 3))
    }

    @Test
    fun theDeviceKindComesFromTheScreenAndUiMode() {
        val normal = android.content.res.Configuration.UI_MODE_TYPE_NORMAL
        assertEquals(DeviceKind(DeviceKind.TABLET, true), DeviceKind.detect(800, normal))
        assertEquals(DeviceKind(DeviceKind.PHONE, true), DeviceKind.detect(411, normal))
        assertEquals(DeviceKind(DeviceKind.UNKNOWN, false), DeviceKind.detect(0, normal))
        val television = android.content.res.Configuration.UI_MODE_TYPE_TELEVISION
        assertEquals(DeviceKind(DeviceKind.UNKNOWN, false), DeviceKind.detect(800, television))
    }
}
