package app.ecrancomun

import android.app.Activity
import android.content.Context
import android.content.res.Configuration
import android.graphics.Point
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.widget.Toast
import org.json.JSONObject
import java.lang.ref.WeakReference
import kotlin.math.roundToInt

/** The native controller supplies the side from the current layout at handover. */
internal data class ScreenOpen(
    val host: String,
    val how: String,
    val place: Int,
    val origin: Origin = Origin.MANUAL,
    // Assigned by the native queue. A new manual open starts without the old revision.
    val revision: Long = 0L,
) {
    val mirror: Boolean get() = how == "mirror"

    /** Keep a remote setup's no-fallback rule only when reopening that exact screen. */
    fun withMatchingOrigin(previous: ScreenOpen?): ScreenOpen =
        if (previous != null && previous.host == host && previous.how == how && previous.place == place) {
            copy(origin = previous.origin)
        } else {
            this
        }
}

/**
 * The UI thread issues tickets. The native worker checks each ticket before a slow
 * operation, so a newer screen choice can skip a queued probe or a stale handover.
 */
internal class ScreenChanges {
    @Volatile
    private var latest = 0L

    fun next(): Long = ++latest

    fun current(ticket: Long): Boolean = ticket == latest

    inline fun <T> ifCurrent(ticket: Long, work: () -> T): T? = if (current(ticket)) work() else null
}

/**
 * Carries out what the setups decide (`crates/ec-android/src/tablet`): open the viewer on a
 * host, close it, or show one line. A daemon thread reads the actions from the core; the
 * probe and the handover run on [Background] like every other blocking native call.
 *
 * Opening connects before leaving: the new host's session starts first (`Native.handover`)
 * and the viewer then takes it over, so the host shown until now stays until the new one
 * streams. Android starts activities only from the app in front, so an action that arrives
 * while the app is in the background shows a line instead.
 */
object Setups {
    private const val TAG = "EcranComun"
    private const val HANDOVER_TIMEOUT_MS = 8_000
    private const val POLL_MS = 1_000

    private val main = Handler(Looper.getMainLooper())

    @Volatile
    private var app: Context? = null

    @Volatile
    private var front: WeakReference<Activity>? = null

    private val changes = ScreenChanges()

    /** Only a successful handover can change the viewer's remembered screen (UI thread only). */
    private var lastOpened: ScreenOpen? = null

    /** Start reading the core's actions (once per process, after `Native.open`). */
    @Synchronized
    fun start(context: Context) {
        if (app != null) return
        app = context.applicationContext
        Thread({
            while (true) {
                val action = runCatching { Native.controlNext(POLL_MS) }.getOrNull() ?: continue
                main.post { handle(action) }
            }
        }, "ec-setups-actions").apply { isDaemon = true }.start()
    }

    fun resumed(activity: Activity) {
        front = WeakReference(activity)
    }

    fun paused(activity: Activity) {
        if (front?.get() === activity) front = null
    }

    private fun handle(json: String) {
        val action = runCatching { JSONObject(json) }.getOrNull() ?: return
        when (action.optString("type")) {
            "open" -> {
                val request = ScreenOpen(
                    action.optString("host"),
                    action.optString("mode"),
                    action.optInt("place", 2),
                    if (action.optString("origin") == "remote") Origin.REMOTE else Origin.MANUAL,
                    action.getLong("revision"),
                )
                open(request)
            }
            "close" -> {
                changes.next()
                ViewerActivity.current?.get()?.takeUnless { it.isFinishing }?.finish()
            }
            "notice" -> notice(action.optString("text"))
        }
    }

    /**
     * Open the saved layout selected on the home page. A one-off connection to another host
     * leaves that choice alone. This sends nothing to the other devices.
     */
    fun openScreen(fingerprint: String, how: String, place: Int) {
        open(ScreenOpen(fingerprint, how, place).withMatchingOrigin(lastOpened))
    }

    /**
     * The viewer's "Switch to Mirror / Extend" on [fingerprint] (UI thread, from the app in
     * front): opens it like a manual choice, at the place last opened. Mirror is the host's
     * main screen as this device's own (`view`: sound and input, as the viewer had it).
     */
    fun switchMode(fingerprint: String, mode: Mode) {
        val how = if (mode == Mode.EXTEND) "extend" else "view"
        val place = lastOpened?.takeIf { it.host == fingerprint }?.place ?: 2
        open(ScreenOpen(fingerprint, how, place))
    }

    fun notice(text: String) {
        val context = app ?: return
        if (text.isNotBlank()) Toast.makeText(context, text, Toast.LENGTH_LONG).show()
    }

    /** What the viewer opens with, decided off the UI thread. */
    private class Launch(
        val host: HostEntry,
        val role: Int,
        val displays: List<DisplayInfo>,
        val limits: StreamLimits,
        val audio: Boolean,
        val notice: ModeChoice.Notice?,
    )

    /** The screen of [activity]: long side, short side, refresh rate, and whether it is landscape. */
    private data class Screen(val long: Int, val short: Int, val refreshHz: Int, val landscape: Boolean)

    private fun screenOf(activity: Activity): Screen {
        val (w, h) = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = activity.windowManager.maximumWindowMetrics.bounds
            bounds.width() to bounds.height()
        } else {
            val p = Point()
            @Suppress("DEPRECATION")
            activity.windowManager.defaultDisplay.getRealSize(p)
            p.x to p.y
        }
        val rate = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            activity.display?.refreshRate
        } else {
            @Suppress("DEPRECATION")
            activity.windowManager.defaultDisplay.refreshRate
        }
        val landscape = activity.resources.configuration.orientation != Configuration.ORIENTATION_PORTRAIT
        return Screen(maxOf(w, h), minOf(w, h), (rate?.takeIf { it > 0f } ?: 60f).roundToInt(), landscape)
    }

    /**
     * Open the requested main screen (`view`), mirror beside its owner (`mirror`), extra
     * screen (`extend`) or last chosen mode (`last`). Only the local `last` action may
     * fall back to mirroring when no extra display is available.
     */
    private fun open(request: ScreenOpen) {
        val (fingerprint, how, place, origin) = request
        val ticket = changes.next()
        val activity = front?.get()
        val context = app ?: return
        if (activity == null) {
            notice(context.getString(R.string.setup_in_background))
            return
        }
        val viewer = (activity as? ViewerActivity)?.visibleSession ?: 0L
        val prefs = ViewerPrefs(activity)
        val mode = when (how) {
            "view", "mirror" -> Mode.MIRROR
            "extend" -> Mode.EXTEND
            else -> prefs.lastMode(fingerprint) ?: Mode.DEFAULT
        }
        val mirror = request.mirror
        val screen = screenOf(activity)
        val settings = prefs.load()
        val preset = prefs.extenderPreset(fingerprint)
        Background.run({
            val host = HostEntry.parseList(Native.hosts()).firstOrNull { it.fingerprint == fingerprint }
                ?: error(context.getString(R.string.setup_not_paired))
            val listed = changes.ifCurrent(ticket) {
                DisplayInfo.parseList(Native.probe(fingerprint, request.revision))
            } ?: return@run null
            val limits = settings.limits(screen.long, screen.short, screen.refreshHz)
            val plan = ModeChoice.plan(
                mode, origin, listed, host.lastDisplay, allowMirrorFallback = how == "last",
            )
            val launch = when (plan) {
                is ModeChoice.Plan.MirrorOn -> Launch(
                    host, ViewerActivity.ROLE_STATION, listOf(plan.display), limits, !mirror, plan.notice,
                )
                is ModeChoice.Plan.MirrorPick -> Launch(
                    host, ViewerActivity.ROLE_STATION, listOf(ModeChoice.pick(plan.displays, host.lastDisplay)),
                    limits, !mirror, plan.notice,
                )
                is ModeChoice.Plan.ExtendOn -> {
                    // The host makes the extra screen at this size; the viewer keeps the orientation.
                    val (w, h) = if (screen.landscape) {
                        Extender.size(screen.long, screen.short, preset)
                    } else {
                        Extender.size(screen.short, screen.long, preset)
                    }
                    Launch(
                        host, ViewerActivity.ROLE_EXTENDER, ModeChoice.byPlace(plan.candidates, place),
                        limits.copy(maxWidth = w, maxHeight = h), false, null,
                    )
                }
                is ModeChoice.Plan.Message -> error(
                    context.getString(
                        when (plan.problem) {
                            ModeChoice.Problem.NO_DISPLAYS -> R.string.no_displays
                            ModeChoice.Problem.NO_EXTRA_SCREEN -> R.string.no_extra_screen
                        },
                    ),
                )
            }
            val l = launch.limits
            val session = changes.ifCurrent(ticket) {
                Native.handover(
                    fingerprint, launch.role, launch.displays.map { it.id }.toIntArray(),
                    l.maxWidth, l.maxHeight, l.kbps, l.fps, false, launch.audio, mirror, HANDOVER_TIMEOUT_MS, viewer, request.revision,
                )
            } ?: return@run null
            val reply = JSONObject(session)
            val handle = reply.getLong("handle")
            // Reversing a pending switch can keep this viewer on its original session.
            // Neither adopt it again nor let stale completion cleanup close that handle.
            if (handle == viewer) return@run null
            Triple(launch, handle, reply.getInt("display"))
        }) { result ->
            result.onSuccess { opened ->
                val (launch, handle, display) = opened ?: return@onSuccess
                if (!changes.current(ticket)) {
                    // A newer open or a close came meanwhile: this one is no longer wanted.
                    Background.execute { Native.stop(handle) }
                    return@onSuccess
                }
                show(launch, handle, display, request)
            }
                .onFailure { if (changes.current(ticket)) notice(it.readable()) }
        }
    }

    /** Show the handed-over session [handle] in a new viewer and close the one shown until now. */
    private fun show(launch: Launch, handle: Long, display: Int, request: ScreenOpen) {
        val activity = front?.get()
        if (activity == null) {
            // Nothing to show it in: the session must not run unseen.
            Background.execute { Native.stop(handle) }
            app?.let { notice(it.getString(R.string.setup_in_background)) }
            return
        }
        launch.notice?.let { if (it == ModeChoice.Notice.FELL_BACK_TO_MIRROR) notice(activity.getString(R.string.extend_fell_back)) }
        val previous = ViewerActivity.current?.get()
        val base = if (launch.role == ViewerActivity.ROLE_EXTENDER) {
            ViewerActivity.extenderIntent(activity, launch.host, launch.displays, null)
        } else {
            ViewerActivity.intent(activity, launch.host, launch.displays.first(), ViewerActivity.ROLE_STATION, synthetic = false)
        }
        Log.i(TAG, "setups: viewer takes over session $handle on display $display")
        activity.startActivity(ViewerActivity.adoptIntent(activity, base, handle, display, request.mirror))
        ViewerPrefs(activity).setLastMode(request.host, if (launch.role == ViewerActivity.ROLE_EXTENDER) Mode.EXTEND else Mode.MIRROR)
        lastOpened = request
        previous?.takeUnless { it.isFinishing }?.finish()
    }
}
