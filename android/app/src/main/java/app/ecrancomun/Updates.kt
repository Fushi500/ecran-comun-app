package app.ecrancomun

import android.Manifest
import android.app.Activity
import android.app.Application
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.lang.ref.WeakReference
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.security.MessageDigest
import java.util.concurrent.Executors

/** Bound metadata after HTTP decompression, including responses without Content-Length. */
internal fun InputStream.readLimited(url: URL, limit: Long): ByteArray {
    val out = ByteArrayOutputStream()
    val buffer = ByteArray(8 * 1024)
    while (true) {
        val n = read(buffer)
        if (n < 0) break
        if (out.size() + n > limit) throw IOException("$url is larger than $limit bytes")
        out.write(buffer, 0, n)
    }
    return out.toByteArray()
}

/**
 * The update address from the settings: the folder that holds `manifest.json` and
 * `manifest.json.sig` (see docs/updates.md). `https://` only; plain `http://` only for
 * this device itself (127.0.0.1, localhost; see network_security_config.xml), for tests. No user info, query or
 * fragment. [base] always ends with `/`.
 */
class UpdateUrl private constructor(val base: String) {
    /** [path] is relative to the base; the Rust check made sure it stays inside it. */
    fun resolve(path: String): URL = URI(base).resolve(path).toURL()

    override fun toString() = base

    companion object {
        private val LOOPBACK = setOf("127.0.0.1", "localhost")

        /** The address, or null when [text] is not an accepted address. */
        fun parse(text: String): UpdateUrl? {
            val uri = try {
                URI(text.trim())
            } catch (_: Exception) {
                return null
            }
            val scheme = uri.scheme?.lowercase() ?: return null
            val host = uri.host?.lowercase()?.takeIf { it.isNotEmpty() } ?: return null
            if (uri.rawUserInfo != null || uri.rawQuery != null || uri.rawFragment != null) return null
            when (scheme) {
                "https" -> {}
                "http" -> if (host !in LOOPBACK) return null
                else -> return null
            }
            val path = uri.rawPath.orEmpty().let { if (it.endsWith("/")) it else "$it/" }
            return UpdateUrl("$scheme://${uri.rawAuthority}$path")
        }
    }
}

/** A newer APK the signed manifest offers (from `Native.updateCheck`). */
data class AndroidUpdate(
    val build: Int,
    val versionCode: Long,
    val commit: String,
    val path: String,
    val sha256: String,
    val size: Long,
) {
    fun toJson(): String = JSONObject()
        .put("build", build)
        .put("versionCode", versionCode)
        .put("commit", commit)
        .put("path", path)
        .put("sha256", sha256)
        .put("size", size)
        .toString()

    companion object {
        fun parse(json: String): AndroidUpdate {
            val o = JSONObject(json)
            return AndroidUpdate(
                build = o.getInt("build"),
                versionCode = o.getLong("versionCode"),
                commit = o.getString("commit"),
                path = o.getString("path"),
                sha256 = o.getString("sha256"),
                size = o.getLong("size"),
            )
        }
    }
}

/**
 * How long until the first periodic check, given the last one at [checkedAt] (0 = never):
 * the rest of the interval, or the whole interval when a check is due now (the caller
 * checks then) or the clock went backwards.
 */
internal fun firstTickDelay(now: Long, checkedAt: Long, interval: Long): Long {
    val rest = interval - (now - checkedAt)
    return if (rest <= 0 || rest > interval) interval else rest
}

/** What the update screen and the banner show. */
data class UpdateState(
    /** A newer APK, or null. */
    val available: AndroidUpdate?,
    /** The last check: when (ms since the epoch, 0 = never) and what it found. */
    val checkedAt: Long,
    val lastResult: String,
    /** A download or install is running. */
    val busy: Boolean,
)

/**
 * Checks the release manifest, offers a newer APK and hands it to the system installer.
 * Everything on the network or the disk runs on its own thread (never on [Background], whose
 * thread serialises the session calls); listeners and callbacks run on the UI thread.
 */
object Updater {
    /** Checks run at start and then every 6 hours while the home page is visible. */
    const val INTERVAL_MS = 6L * 60 * 60 * 1000
    private const val MAX_MANIFEST = 64 * 1024L
    private const val MAX_SIGNATURE = 1024L
    private const val TIMEOUT_MS = 15_000
    private const val CHANNEL = "updates"
    private const val NOTIFICATION_ID = 1
    private const val CONFIRM_NOTIFICATION_ID = 2

    private val executor = Executors.newSingleThreadExecutor { r -> Thread(r, "ec-update").apply { isDaemon = true } }
    private val main = Handler(Looper.getMainLooper())
    private val listeners = mutableListOf<(UpdateState) -> Unit>()
    private var started = false
    /** The periodic check, posted only while a listener (the visible hosts screen) exists. */
    private var tick: Runnable? = null
    /** This app's activity in the foreground, if any (main thread only). */
    private var resumed: WeakReference<Activity>? = null
    private var tracking = false
    /** The installer's confirmation screen waiting for an activity of this app to resume. */
    private var pendingConfirm: Pair<Int, Intent>? = null
    @Volatile private var busy = false
    /** A check is queued or running; another one is not needed. */
    private val checking = java.util.concurrent.atomic.AtomicBoolean(false)

    /** This app's own `versionCode` and `versionName`. */
    val versionCode: Long get() = BuildConfig.VERSION_CODE.toLong()
    val versionName: String get() = BuildConfig.VERSION_NAME
    val isDevBuild: Boolean get() = BuildConfig.VERSION_NAME.endsWith("+dev")

    private fun prefs(context: Context) =
        context.applicationContext.getSharedPreferences("updates", Context.MODE_PRIVATE)

    fun address(context: Context): String = prefs(context).getString("url", "").orEmpty()

    /** Saves the address (empty turns updates off) and checks at once. */
    fun setAddress(context: Context, text: String) {
        val app = context.applicationContext
        prefs(app).edit().putString("url", text.trim()).remove("available").remove("checked_at").remove("result").apply()
        publish(app)
        if (text.isNotBlank()) check(app)
    }

    fun state(context: Context): UpdateState {
        if (!BuildConfig.HAS_RELEASE_KEY) return UpdateState(null, 0L, "", false)
        val p = prefs(context)
        val available = p.getString("available", null)
            ?.let { runCatching { AndroidUpdate.parse(it) }.getOrNull() }
            // Installed meanwhile (or the app was installed by hand): nothing to offer.
            ?.takeIf { it.versionCode > versionCode }
        return UpdateState(available, p.getLong("checked_at", 0), p.getString("result", "").orEmpty(), busy)
    }

    /** The first listener starts the periodic check (a check due now runs from `checkIfDue`). */
    fun addListener(context: Context, listener: (UpdateState) -> Unit) {
        listeners += listener
        if (!BuildConfig.HAS_RELEASE_KEY || listeners.size != 1 || tick != null) return
        val app = context.applicationContext
        val next = object : Runnable {
            override fun run() {
                check(app)
                main.postDelayed(this, INTERVAL_MS)
            }
        }
        tick = next
        main.postDelayed(next, firstTickDelay(System.currentTimeMillis(), prefs(app).getLong("checked_at", 0), INTERVAL_MS))
    }

    /** The last listener gone stops the periodic check. */
    fun removeListener(listener: (UpdateState) -> Unit) {
        listeners -= listener
        if (listeners.isEmpty()) {
            tick?.let { main.removeCallbacks(it) }
            tick = null
        }
    }

    private fun publish(context: Context) {
        val state = state(context)
        main.post { listeners.toList().forEach { it(state) } }
    }

    /** Called when the main screen opens: the first check of this process now, later ones when due. */
    fun start(context: Context) {
        val app = context.applicationContext
        track(app)
        if (started) {
            checkIfDue(app)
            return
        }
        started = true
        check(app)
    }

    /** Follows which activity of this app is in the foreground (once per process). */
    fun track(context: Context) {
        if (tracking) return
        tracking = true
        val app = context.applicationContext as Application
        app.registerActivityLifecycleCallbacks(object : Application.ActivityLifecycleCallbacks {
            override fun onActivityResumed(activity: Activity) {
                resumed = WeakReference(activity)
                launchPendingConfirm(activity)
            }

            override fun onActivityPaused(activity: Activity) {
                if (resumed?.get() === activity) resumed = null
            }

            override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) {}
            override fun onActivityStarted(activity: Activity) {}
            override fun onActivityStopped(activity: Activity) {}
            override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) {}
            override fun onActivityDestroyed(activity: Activity) {}
        })
    }

    /**
     * The installer asks for the user's confirmation of [session]. An activity of this app in the
     * foreground opens the system's Install screen at once. In the background Android 14 and later
     * drop that start, so the screen waits for the next activity of this app to resume, and a
     * notification ("Tap to install bN") brings the app forward. The session stays open meanwhile.
     */
    fun confirmInstall(context: Context, session: Int, confirm: Intent) {
        track(context)
        val activity = resumed?.get()?.takeIf { !it.isFinishing && !it.isDestroyed }
        if (activity != null) {
            openConfirm(activity, confirm)
            return
        }
        pendingConfirm = session to confirm
        notifyConfirm(context.applicationContext)
    }

    private fun launchPendingConfirm(activity: Activity) {
        val (_, confirm) = pendingConfirm ?: return
        pendingConfirm = null
        cancelConfirmNotification(activity)
        openConfirm(activity, confirm)
    }

    private fun openConfirm(activity: Activity, confirm: Intent) {
        try {
            activity.startActivity(confirm)
        } catch (e: Exception) {
            installFinished(activity, activity.getString(R.string.update_install_failed, e.readable()))
        }
    }

    /** A final answer for [session]: its confirmation is no longer needed. */
    fun sessionFinished(context: Context, session: Int) {
        if (pendingConfirm?.first == session) {
            pendingConfirm = null
            cancelConfirmNotification(context)
        }
    }

    private fun cancelConfirmNotification(context: Context) {
        context.getSystemService(NotificationManager::class.java)?.cancel(CONFIRM_NOTIFICATION_ID)
    }

    /** A check when the last one is older than the interval (the handler's clock stops in deep sleep). */
    fun checkIfDue(context: Context) {
        val last = prefs(context).getLong("checked_at", 0)
        if (System.currentTimeMillis() - last >= INTERVAL_MS) check(context)
    }

    /** Fetch and verify the manifest; remember a newer APK and notify once per build. */
    fun check(context: Context) {
        if (!BuildConfig.HAS_RELEASE_KEY) return
        val app = context.applicationContext
        val url = UpdateUrl.parse(address(app)) ?: return
        if (!checking.compareAndSet(false, true)) return
        executor.execute {
            val result = try {
                runCatching {
                    val manifest = get(url.resolve("manifest.json"), MAX_MANIFEST, TIMEOUT_MS)
                    val signature = get(url.resolve("manifest.json.sig"), MAX_SIGNATURE, TIMEOUT_MS)
                    Native.updateCheck(manifest, signature, versionCode)?.let(AndroidUpdate::parse)
                }
            } finally {
                checking.set(false)
            }
            val p = prefs(app)
            // The address changed while this check ran: its answer is for the old one.
            if (UpdateUrl.parse(address(app))?.base != url.base) {
                check(app)
                return@execute
            }
            val edit = p.edit().putLong("checked_at", System.currentTimeMillis())
            result.onSuccess { update ->
                if (update == null) {
                    edit.remove("available").putString("result", "up to date")
                } else {
                    edit.putString("available", update.toJson()).putString("result", "build ${update.build} is out")
                }
            }.onFailure { edit.putString("result", it.readable()) }
            edit.apply()
            result.getOrNull()?.let { notifyOnce(app, it) }
            publish(app)
        }
    }

    /**
     * Download [update] to the cache, check its size and sha256, and hand it to the system
     * installer, which asks the user to confirm. [failed] gets a readable message on the UI thread.
     */
    fun install(context: Context, update: AndroidUpdate, failed: (String) -> Unit) {
        val app = context.applicationContext
        val url = UpdateUrl.parse(address(app))
        if (url == null) {
            failed("no update address")
            return
        }
        if (busy) return
        busy = true
        publish(app)
        executor.execute {
            val result = runCatching {
                val apk = download(app, url, update)
                commit(app, apk)
            }
            main.post {
                busy = false
                publish(app)
                result.onFailure { failed(it.readable()) }
            }
        }
    }

    private fun download(context: Context, url: UpdateUrl, update: AndroidUpdate): File {
        val dir = File(context.cacheDir, "updates")
        dir.mkdirs()
        // Older downloads are not needed any more.
        dir.listFiles()?.forEach { it.delete() }
        val partial = File(dir, "ecran-comun-${update.build}.apk.partial")
        val digest = MessageDigest.getInstance("SHA-256")
        var total = 0L
        open(url.resolve(update.path), timeoutMs = 60_000).use { body ->
            partial.outputStream().use { out ->
                val buffer = ByteArray(64 * 1024)
                while (true) {
                    val n = body.read(buffer)
                    if (n < 0) break
                    total += n
                    if (total > update.size) throw IOException("the download is larger than the manifest's ${update.size} bytes")
                    digest.update(buffer, 0, n)
                    out.write(buffer, 0, n)
                }
            }
        }
        if (total != update.size) {
            partial.delete()
            throw IOException("the download has $total bytes, the manifest says ${update.size}")
        }
        val hash = digest.digest().joinToString("") { "%02x".format(it) }
        if (hash != update.sha256.lowercase()) {
            partial.delete()
            throw IOException("the download's sha256 does not match the manifest")
        }
        val apk = File(dir, "ecran-comun-${update.build}.apk")
        if (!partial.renameTo(apk)) throw IOException("could not keep the download")
        return apk
    }

    /** One PackageInstaller session for [apk]; the result arrives at [InstallReceiver]. */
    private fun commit(context: Context, apk: File) {
        val installer = context.packageManager.packageInstaller
        val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
            // Only an update of this app: any other package name is refused.
            setAppPackageName(context.packageName)
            setSize(apk.length())
        }
        val id = installer.createSession(params)
        try {
            installer.openSession(id).use { session ->
                session.openWrite("ecran-comun.apk", 0, apk.length()).use { out ->
                    apk.inputStream().use { it.copyTo(out) }
                    session.fsync(out)
                }
                val intent = Intent(context, InstallReceiver::class.java).setPackage(context.packageName)
                // Mutable: the installer adds the status extras. Explicit, so Android 14 allows it.
                val pending = PendingIntent.getBroadcast(
                    context,
                    id,
                    intent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE,
                )
                session.commit(pending.intentSender)
            }
        } catch (e: Exception) {
            runCatching { installer.abandonSession(id) }
            throw e
        }
    }

    /** The installer's answer to the last session. */
    fun installFinished(context: Context, message: String?) {
        if (message != null) {
            prefs(context).edit().putString("result", message).apply()
        }
        publish(context.applicationContext)
    }

    private fun open(url: URL, timeoutMs: Int): InputStream {
        val connection = url.openConnection() as HttpURLConnection
        connection.instanceFollowRedirects = false
        connection.connectTimeout = TIMEOUT_MS
        connection.readTimeout = timeoutMs
        connection.useCaches = false
        val code = connection.responseCode
        if (code != HttpURLConnection.HTTP_OK) {
            connection.disconnect()
            throw IOException("$url answered HTTP $code")
        }
        return connection.inputStream
    }

    /** At most [limit] bytes of [url]; more is an error. */
    private fun get(url: URL, limit: Long, timeoutMs: Int): ByteArray =
        open(url, timeoutMs).use { it.readLimited(url, limit) }

    /** The notification manager with the updates channel, or null without the permission. */
    private fun notifications(context: Context): NotificationManager? {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            return null
        }
        val manager = context.getSystemService(NotificationManager::class.java) ?: return null
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, context.getString(R.string.update_channel), NotificationManager.IMPORTANCE_DEFAULT),
        )
        return manager
    }

    /**
     * "Tap to install bN": opens the app as its launcher icon does (the task comes forward as it
     * was), and the resumed activity opens the waiting Install screen.
     */
    private fun notifyConfirm(context: Context) {
        val manager = notifications(context) ?: return
        val launch = context.packageManager.getLaunchIntentForPackage(context.packageName)
            ?.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED)
            ?: return
        val open = PendingIntent.getActivity(
            context,
            1,
            launch,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val build = state(context).available?.build
        val title = if (build != null) {
            context.getString(R.string.update_tap_to_install, build)
        } else {
            context.getString(R.string.update_tap_to_install_any)
        }
        val notification = Notification.Builder(context, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle(title)
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        manager.notify(CONFIRM_NOTIFICATION_ID, notification)
    }

    /** A notification for [update], once per build. */
    private fun notifyOnce(context: Context, update: AndroidUpdate) {
        val p = prefs(context)
        if (p.getInt("notified_build", -1) == update.build) return
        val manager = notifications(context) ?: return
        val open = PendingIntent.getActivity(
            context,
            0,
            Intent(context, MenuActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val notification = Notification.Builder(context, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle(context.getString(R.string.update_banner, update.build))
            .setContentText(context.getString(R.string.update_notification_text))
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        manager.notify(NOTIFICATION_ID, notification)
        p.edit().putInt("notified_build", update.build).apply()
    }
}
