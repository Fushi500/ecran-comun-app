package app.ecrancomun

import android.content.Context
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * A small session log in app-private storage (`files/logs/viewer.log`), so a test run on a
 * device can be read later over adb (`adb exec-out run-as <package> cat files/logs/viewer.log`)
 * even when logcat has rolled over. Holds session starts, connection events, refusals, the
 * decoder in use and the once-a-second stats (video and audio). Never clipboard contents.
 * Capped at [MAX_BYTES], keeping one older file (`viewer.log.1`).
 */
object SessionLog {
    private const val MAX_BYTES = 1_000_000L
    private var file: File? = null
    private val stamp = SimpleDateFormat("yyyy-MM-dd HH:mm:ss.SSS", Locale.ROOT)

    fun init(context: Context) {
        synchronized(this) {
            if (file != null) return
            val dir = File(context.filesDir, "logs").apply { mkdirs() }
            file = File(dir, "viewer.log")
        }
    }

    fun line(text: String) {
        synchronized(this) {
            val f = file ?: return
            runCatching {
                if (f.length() > MAX_BYTES) {
                    val old = File(f.parentFile, "viewer.log.1")
                    old.delete()
                    f.renameTo(old)
                }
                f.appendText("${stamp.format(Date())} $text\n")
            }
        }
    }
}
