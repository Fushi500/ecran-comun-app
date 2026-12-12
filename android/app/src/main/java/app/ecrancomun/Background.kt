package app.ecrancomun

import android.content.Context
import android.content.res.Configuration
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import java.io.File
import java.util.concurrent.Executors

/**
 * One thread for every blocking native call (open, pair, probe, start, stop). Running them
 * in order also guarantees a probe never overlaps a session that is still stopping.
 */
object Background {
    private val executor = Executors.newSingleThreadExecutor { r -> Thread(r, "ec-native").apply { isDaemon = true } }
    private val main = Handler(Looper.getMainLooper())

    /** Run [work] in the background, then [done] on the UI thread with its result. */
    fun <T> run(work: () -> T, done: (Result<T>) -> Unit) {
        executor.execute {
            val result = runCatching(work)
            main.post { done(result) }
        }
    }

    /** Fire and forget; errors are dropped. */
    fun execute(work: () -> Unit) {
        executor.execute { runCatching(work) }
    }

    /** Open the native core once per process. Call from background work only. */
    fun ensureOpen(context: Context): String {
        val app = context.applicationContext
        val dir = File(app.filesDir, "state")
        dir.mkdirs()
        val name = Settings.Global.getString(app.contentResolver, Settings.Global.DEVICE_NAME)
            ?.takeIf { it.isNotBlank() } ?: Build.MODEL
        val config = app.resources.configuration
        val kind = DeviceKind.detect(config.smallestScreenWidthDp, config.uiMode and Configuration.UI_MODE_TYPE_MASK)
        val fingerprint = Native.open(dir.path, name, kind.product, kind.sure)
        Setups.start(app)
        return fingerprint
    }
}

/** What this device is in setups (`docs/setups.md` section 1), from its screen and UI mode. */
data class DeviceKind(val product: Int, val sure: Boolean) {
    companion object {
        const val UNKNOWN = 0
        const val TABLET = 2
        const val PHONE = 3

        /** [uiModeType] is `uiMode and UI_MODE_TYPE_MASK`. */
        fun detect(smallestWidthDp: Int, uiModeType: Int): DeviceKind = when {
            uiModeType != Configuration.UI_MODE_TYPE_NORMAL && uiModeType != Configuration.UI_MODE_TYPE_UNDEFINED ->
                DeviceKind(UNKNOWN, false)
            smallestWidthDp >= 600 -> DeviceKind(TABLET, true)
            smallestWidthDp > 0 -> DeviceKind(PHONE, true)
            else -> DeviceKind(UNKNOWN, false)
        }
    }
}

/** A readable message for a failed native call. */
fun Throwable.readable(): String = message?.takeIf { it.isNotBlank() } ?: javaClass.simpleName
