package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Test

class FirstTickDelayTest {
    private val interval = 6_000L

    @Test
    fun theRestOfTheIntervalAfterARecentCheck() {
        assertEquals(4_000L, firstTickDelay(now = 12_000, checkedAt = 10_000, interval = interval))
    }

    @Test
    fun aWholeIntervalWhenACheckIsDueOrNeverRan() {
        assertEquals(interval, firstTickDelay(now = 20_000, checkedAt = 10_000, interval = interval))
        assertEquals(interval, firstTickDelay(now = 16_000, checkedAt = 10_000, interval = interval))
        assertEquals(interval, firstTickDelay(now = 1_000_000, checkedAt = 0, interval = interval))
    }

    @Test
    fun aWholeIntervalWhenTheClockWentBackwards() {
        assertEquals(interval, firstTickDelay(now = 5_000, checkedAt = 10_000, interval = interval))
    }
}
