package app.ecrancomun

import android.content.Context

/** Image quality presets (the options dialog), as a bitrate cap in kbps (0 = no cap). */
enum class Quality(val kbps: Int) { BEST(0), BALANCED(8_000), LOW(3_000) }

/** Frame rate cap; DISPLAY follows this screen's refresh rate (at most 120). */
enum class FpsCap(val fps: Int) { FPS_30(30), FPS_60(60), DISPLAY(0) }

/** The picture size asked from the host. */
enum class Resolution { NATIVE, FIT_SCREEN, P1080, P720 }

/** What `Native.start` gets for the stream. */
data class StreamLimits(val maxWidth: Int, val maxHeight: Int, val kbps: Int, val fps: Int)

/** The viewer's saved choices. Plain values; [ViewerPrefs] loads and saves them. */
data class ViewerSettings(
    val mouseMode: Boolean = false,
    val showQualityMonitor: Boolean = false,
    val reverseWheel: Boolean = false,
    val swapButtons: Boolean = false,
    val scaleMode: ScaleMode = ScaleMode.ADAPTIVE,
    val customPercent: Int = 100,
    val quality: Quality = Quality.BALANCED,
    val fpsCap: FpsCap = FpsCap.DISPLAY,
    val resolution: Resolution = Resolution.FIT_SCREEN,
    val virtualMouse: Boolean = false,
) {
    /** Limits for a screen of [screenLong] x [screenShort] pixels at [refreshHz]. */
    fun limits(screenLong: Int, screenShort: Int, refreshHz: Int): StreamLimits {
        val (w, h) = when (resolution) {
            Resolution.NATIVE -> 0 to 0
            Resolution.FIT_SCREEN -> screenLong to screenShort
            Resolution.P1080 -> 1920 to 1080
            Resolution.P720 -> 1280 to 720
        }
        val displayFps = refreshHz.coerceIn(1, 120)
        val fps = if (fpsCap == FpsCap.DISPLAY) displayFps else minOf(fpsCap.fps, displayFps)
        return StreamLimits(w, h, quality.kbps, fps)
    }
}

/** Loads and saves [ViewerSettings] and the per-host Mac choice. */
class ViewerPrefs(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("viewer", Context.MODE_PRIVATE)

    fun load() = ViewerSettings(
        mouseMode = prefs.getBoolean("mouse_mode", false),
        showQualityMonitor = prefs.getBoolean("quality_monitor", false),
        reverseWheel = prefs.getBoolean("reverse_wheel", false),
        swapButtons = prefs.getBoolean("swap_buttons", false),
        scaleMode = enumOr(prefs.getString("scale_mode", null), ScaleMode.ADAPTIVE),
        customPercent = prefs.getInt("custom_percent", 100),
        quality = enumOr(prefs.getString("quality", null), Quality.BALANCED),
        fpsCap = enumOr(prefs.getString("fps_cap", null), FpsCap.DISPLAY),
        resolution = enumOr(prefs.getString("resolution", null), Resolution.FIT_SCREEN),
        virtualMouse = prefs.getBoolean("virtual_mouse", false),
    )

    fun save(s: ViewerSettings) {
        prefs.edit()
            .putBoolean("mouse_mode", s.mouseMode)
            .putBoolean("quality_monitor", s.showQualityMonitor)
            .putBoolean("reverse_wheel", s.reverseWheel)
            .putBoolean("swap_buttons", s.swapButtons)
            .putString("scale_mode", s.scaleMode.name)
            .putInt("custom_percent", s.customPercent)
            .putString("quality", s.quality.name)
            .putString("fps_cap", s.fpsCap.name)
            .putString("resolution", s.resolution.name)
            .putBoolean("virtual_mouse", s.virtualMouse)
            .apply()
    }

    /** True, false, or null (guess from the host name) for a host's Mac keys. */
    fun macHost(fingerprint: String): Boolean? =
        when (prefs.getInt("mac_$fingerprint", -1)) {
            0 -> false
            1 -> true
            else -> null
        }

    fun setMacHost(fingerprint: String, mac: Boolean) {
        prefs.edit().putInt("mac_$fingerprint", if (mac) 1 else 0).apply()
    }

    /** The extender size chosen for a host (Comfortable when never chosen). */
    fun extenderPreset(fingerprint: String): ExtenderPreset =
        ExtenderPreset.parse(prefs.getString("extender_$fingerprint", null)) ?: ExtenderPreset.COMFORTABLE

    fun setExtenderPreset(fingerprint: String, preset: ExtenderPreset) {
        prefs.edit().putString("extender_$fingerprint", preset.name).apply()
    }

    /** The last Mirror or Extend choice for a host, or null when none was made. */
    fun lastMode(fingerprint: String): Mode? = Mode.parse(prefs.getString("mode_$fingerprint", null))

    fun setLastMode(fingerprint: String, mode: Mode) {
        prefs.edit().putString("mode_$fingerprint", mode.name).apply()
    }

    private inline fun <reified T : Enum<T>> enumOr(name: String?, default: T): T =
        enumValues<T>().firstOrNull { it.name == name } ?: default
}
