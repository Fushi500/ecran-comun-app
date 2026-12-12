package app.ecrancomun

/** What the user (or a host) wants to see: the host's real screen, or an extra screen of it. */
enum class Mode {
    /** The host's real screen (the viewer on a station display). */
    MIRROR,

    /** An extra screen of the host (the viewer as an extender on a virtual display). */
    EXTEND,
    ;

    /** The other choice. */
    val other: Mode get() = if (this == MIRROR) EXTEND else MIRROR

    companion object {
        /** What a host with no saved choice gets. */
        val DEFAULT = EXTEND

        fun parse(name: String?): Mode? = entries.firstOrNull { it.name.equals(name, ignoreCase = true) }
    }
}

/** Who asked: the user tapping a button, or a host telling the tablet what to do. */
enum class Origin { MANUAL, REMOTE }

/**
 * Decides what to open for a [Mode] and [Origin] once the host's displays are known.
 * Pure values, no Android: unit tested.
 */
object ModeChoice {
    /** One short line to show with a [Plan]. */
    enum class Notice {
        /** A generic connection used the last mode, but this host has no extra display. */
        FELL_BACK_TO_MIRROR,
    }

    /** Why nothing is opened. */
    enum class Problem {
        /** The host lists no displays at all. */
        NO_DISPLAYS,

        /** An explicit Extend request requires a virtual display. */
        NO_EXTRA_SCREEN,
    }

    sealed interface Plan {
        /** Mirror one display. */
        data class MirrorOn(val display: DisplayInfo, val notice: Notice? = null) : Plan

        /** Mirror, with several real screens to pick from. */
        data class MirrorPick(val displays: List<DisplayInfo>, val notice: Notice? = null) : Plan

        /** Extend: the virtual displays to try in turn. */
        data class ExtendOn(val candidates: List<DisplayInfo>) : Plan

        /** Show [problem] and open nothing. */
        data class Message(val problem: Problem) : Plan
    }

    /**
     * What to open. [wantedDisplay] is a display to mirror: the saved one (matched on real
     * screens only) or, with [explicitDisplay], one a test names (any listed display).
     * Only a generic connection that resumes the last mode may use [allowMirrorFallback].
     * Selecting Extend explicitly must never open the main desktop with input and audio.
     */
    fun plan(
        mode: Mode,
        origin: Origin,
        listed: List<DisplayInfo>,
        wantedDisplay: Int? = null,
        explicitDisplay: Boolean = false,
        allowMirrorFallback: Boolean = false,
    ): Plan {
        if (listed.isEmpty()) return Plan.Message(Problem.NO_DISPLAYS)
        if (mode == Mode.EXTEND) {
            val virtual = listed.filter { it.isVirtual }
            if (virtual.isNotEmpty()) return Plan.ExtendOn(virtual)
            if (origin == Origin.REMOTE || !allowMirrorFallback) return Plan.Message(Problem.NO_EXTRA_SCREEN)
            return mirror(listed, wantedDisplay, explicitDisplay, Notice.FELL_BACK_TO_MIRROR)
        }
        return mirror(listed, wantedDisplay, explicitDisplay, null)
    }

    /** The display to mirror without asking (a setup or the menu): the [wanted] one, else the first. */
    fun pick(displays: List<DisplayInfo>, wanted: Int?): DisplayInfo =
        displays.firstOrNull { it.id == wanted } ?: displays.first()

    /**
     * The virtual displays to try for the [place]-th screen (2nd, 3rd...): the
     * `(place - 2)`-th first, then the following ones, wrapping (as the desktop extender does).
     */
    fun byPlace(virtual: List<DisplayInfo>, place: Int): List<DisplayInfo> {
        val start = (place - 2).takeIf { it in virtual.indices } ?: 0
        return virtual.drop(start) + virtual.take(start)
    }

    private fun mirror(listed: List<DisplayInfo>, wanted: Int?, explicit: Boolean, notice: Notice?): Plan {
        // Virtual displays are for Extend; Mirror shows the real screens, unless the host has only virtual ones.
        val displays = listed.filter { !it.isVirtual }.ifEmpty { listed }
        val chosen = wanted?.let { id -> (if (explicit) listed else displays).firstOrNull { it.id == id } }
        return when {
            chosen != null -> Plan.MirrorOn(chosen, notice)
            displays.size == 1 -> Plan.MirrorOn(displays[0], notice)
            else -> Plan.MirrorPick(displays, notice)
        }
    }
}
