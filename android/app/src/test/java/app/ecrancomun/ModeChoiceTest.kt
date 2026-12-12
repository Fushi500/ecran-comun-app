package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import app.ecrancomun.ModeChoice.Notice
import app.ecrancomun.ModeChoice.Plan
import app.ecrancomun.ModeChoice.Problem

class ModeChoiceTest {
    private fun real(id: Int) = DisplayInfo(id, "Screen $id", 1920, 1080, 60, false)
    private fun virtual(id: Int) = DisplayInfo(id, "Virtual $id", 1920, 1080, 60, true)

    @Test
    fun extendWithVirtualDisplaysTriesThemInOrder() {
        val plan = ModeChoice.plan(Mode.EXTEND, Origin.MANUAL, listOf(real(1), virtual(2), virtual(3)))
        assertEquals(Plan.ExtendOn(listOf(virtual(2), virtual(3))), plan)
        // A host's instruction gets the same.
        assertEquals(plan, ModeChoice.plan(Mode.EXTEND, Origin.REMOTE, listOf(real(1), virtual(2), virtual(3))))
    }

    @Test
    fun explicitExtendNeverOpensTheMainDesktopOrItsAudio() {
        for (listed in listOf(listOf(real(1)), listOf(real(1), real(2)))) {
            val result = ModeChoice.plan(Mode.EXTEND, Origin.MANUAL, listed, wantedDisplay = 1)
            assertEquals(Plan.Message(Problem.NO_EXTRA_SCREEN), result)
        }
    }

    @Test
    fun resumingTheLastModeCanStillFallBackToMirror() {
        val plan = ModeChoice.plan(Mode.EXTEND, Origin.MANUAL, listOf(real(1)), allowMirrorFallback = true)
        assertEquals(Plan.MirrorOn(real(1), Notice.FELL_BACK_TO_MIRROR), plan)
        val several = ModeChoice.plan(Mode.EXTEND, Origin.MANUAL, listOf(real(1), real(2)), allowMirrorFallback = true)
        assertEquals(Plan.MirrorPick(listOf(real(1), real(2)), Notice.FELL_BACK_TO_MIRROR), several)
    }

    @Test
    fun extendWithoutVirtualFromAHostOpensNothing() {
        val plan = ModeChoice.plan(Mode.EXTEND, Origin.REMOTE, listOf(real(1), real(2)), allowMirrorFallback = true)
        assertEquals(Plan.Message(Problem.NO_EXTRA_SCREEN), plan)
    }

    @Test
    fun mirrorWithOneRealScreenOpensIt() {
        // The virtual display is left to Extend.
        assertEquals(Plan.MirrorOn(real(1)), ModeChoice.plan(Mode.MIRROR, Origin.MANUAL, listOf(real(1), virtual(2))))
    }

    @Test
    fun mirrorWithSeveralRealScreensAsksWhichOne() {
        val plan = ModeChoice.plan(Mode.MIRROR, Origin.MANUAL, listOf(real(1), real(2), virtual(3)))
        assertEquals(Plan.MirrorPick(listOf(real(1), real(2))), plan)
    }

    @Test
    fun mirrorOnAHostWithOnlyVirtualDisplaysUsesTheListedOnes() {
        assertEquals(Plan.MirrorOn(virtual(4)), ModeChoice.plan(Mode.MIRROR, Origin.MANUAL, listOf(virtual(4))))
        assertEquals(
            Plan.MirrorPick(listOf(virtual(4), virtual(5))),
            ModeChoice.plan(Mode.MIRROR, Origin.MANUAL, listOf(virtual(4), virtual(5))),
        )
    }

    @Test
    fun noDisplaysOpensNothingWhateverWasAsked() {
        for (mode in Mode.entries) for (origin in Origin.entries) {
            assertEquals(Plan.Message(Problem.NO_DISPLAYS), ModeChoice.plan(mode, origin, emptyList()))
        }
    }

    @Test
    fun aWantedDisplayIsMirroredWithoutAsking() {
        val listed = listOf(real(1), real(2), virtual(3))
        assertEquals(Plan.MirrorOn(real(2)), ModeChoice.plan(Mode.MIRROR, Origin.MANUAL, listed, wantedDisplay = 2))
        // A saved choice only matches real screens; a named one may be virtual.
        assertEquals(
            Plan.MirrorPick(listOf(real(1), real(2))),
            ModeChoice.plan(Mode.MIRROR, Origin.MANUAL, listed, wantedDisplay = 3),
        )
        assertEquals(
            Plan.MirrorOn(virtual(3)),
            ModeChoice.plan(Mode.MIRROR, Origin.MANUAL, listed, wantedDisplay = 3, explicitDisplay = true),
        )
    }

    @Test
    fun modeParsingAndDefault() {
        assertEquals(Mode.EXTEND, Mode.DEFAULT)
        assertEquals(Mode.MIRROR, Mode.parse("Mirror"))
        assertEquals(Mode.EXTEND, Mode.parse("extend"))
        assertNull(Mode.parse("view"))
        assertNull(Mode.parse(null))
        assertEquals(Mode.EXTEND, Mode.MIRROR.other)
        assertEquals(Mode.MIRROR, Mode.EXTEND.other)
    }
}
