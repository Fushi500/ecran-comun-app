package app.ecrancomun

import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * How large the host's extra screen is made for this device. The Mac creates the virtual
 * display at 1x (no Retina), so asking for the tablet's own pixels gives tiny text;
 * [factor] is how much larger the host's UI shows.
 */
enum class ExtenderPreset(val factor: Double) {
    /** About 1.6x larger UI (2560x1600 asks for 1600x1000). The default. */
    COMFORTABLE(1.6),

    /** 2x larger UI (2560x1600 asks for 1280x800). */
    LARGE(2.0),

    /** 1:1 pixels (the screen's own size). */
    NATIVE(1.0),
    ;

    companion object {
        fun parse(name: String?): ExtenderPreset? = entries.firstOrNull { it.name.equals(name, ignoreCase = true) }
    }
}

/** Extender sizing and subscription answers; plain values, unit tested. */
object Extender {
    const val MIN_SIDE = 640
    const val MAX_SIDE = 8192

    /**
     * The virtual display size to ask for on a [screenWidth] x [screenHeight] screen (in
     * its current orientation): the screen divided by the preset's factor, aspect kept,
     * each side within [MIN_SIDE]..[MAX_SIDE] (scaled as a whole while the aspect allows),
     * and even.
     */
    fun size(screenWidth: Int, screenHeight: Int, preset: ExtenderPreset): Pair<Int, Int> {
        if (screenWidth <= 0 || screenHeight <= 0) return 1920 to 1080
        var w = screenWidth / preset.factor
        var h = screenHeight / preset.factor
        val short = min(w, h)
        if (short < MIN_SIDE) {
            val up = MIN_SIDE / short
            w *= up
            h *= up
        }
        val long = max(w, h)
        if (long > MAX_SIDE) {
            val down = MAX_SIDE / long
            w *= down
            h *= down
        }
        return even(w) to even(h)
    }

    private fun even(v: Double): Int = ((v / 2).roundToInt() * 2).coerceIn(MIN_SIDE, MAX_SIDE)

    /** What a refused extender subscription means for the app. */
    enum class Refusal {
        /** Another device streams this virtual display: try the next one. */
        IN_USE,

        /** The host is still removing the previous screen or starting this one: ask again. */
        RETRY,

        /** Anything else: show it. */
        OTHER,
    }

    /** Classify the host's refusal text (`ec-core` host.rs and the macOS backend). */
    fun classify(reason: String): Refusal {
        val r = reason.lowercase()
        return when {
            "another device" in r -> Refusal.IN_USE
            "still being removed" in r || "still starting" in r -> Refusal.RETRY
            else -> Refusal.OTHER
        }
    }

    /** How long a refused subscription is retried while the host removes the old screen. */
    const val RETRY_WINDOW_MS = 10_000L
    const val RETRY_DELAY_MS = 1_000L
}
