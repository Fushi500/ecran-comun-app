package app.ecrancomun

import android.annotation.SuppressLint
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Point
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.PixelCopy
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import org.json.JSONObject
import kotlin.math.hypot
import kotlin.math.roundToInt

/**
 * Mode 1 (and mode 3 as an extender): the host's display, laid out and driven like
 * RustDesk's mobile remote page (docs/android-viewer-ux.md). The picture sits on a
 * zoomable canvas ([CanvasModel]); touch goes through [TouchMapper] in touch or mouse
 * mode. On top, after the design (`M-Viewer-*`, `M-Options`, `M-States`): the floating
 * pill bar and round button, the key row, the gesture help, the More menu, the options
 * sheet, the quality monitor and the session states, all drawn in the viewer's own view
 * tree so it stays immersive. The session runs only while the activity is in the foreground.
 */
class ViewerActivity : Activity(), SurfaceHolder.Callback {
    private val main = Handler(Looper.getMainLooper())

    private lateinit var fingerprint: String
    private var hostName = ""
    private var role = ROLE_STATION
    private var displayId = 0
    private var hostWidth = 1920
    private var hostHeight = 1080
    private var videoWidth = 0
    private var videoHeight = 0
    private var synthetic = false
    private var displays: List<DisplayInfo> = emptyList()

    private lateinit var prefs: ViewerPrefs
    private var settings = ViewerSettings()
    private var macOverride: Boolean? = null
    private val mac: Boolean get() = macOverride ?: KeyRow.looksLikeMac(hostName)

    // Views
    private lateinit var ui: Ui
    private lateinit var root: FrameLayout
    private lateinit var surfaceView: SurfaceView
    private lateinit var frozenPicture: ImageView
    private lateinit var freezeBar: LinearLayout
    private lateinit var freezeStatus: TextView
    private lateinit var freezeAudio: TextView
    private lateinit var resumeButton: TextView
    private lateinit var monitor: LinearLayout
    private lateinit var monitorValues: TextView
    private lateinit var keyInput: KeyInputView
    private lateinit var stateLayer: FrameLayout
    private lateinit var stateCard: LinearLayout
    private lateinit var stateSpinner: SpinnerView
    private lateinit var stateIcon: ImageView
    private lateinit var stateTitle: TextView
    private lateinit var stateDetail: TextView
    private lateinit var bottom: LinearLayout
    private lateinit var fabRow: FrameLayout
    private lateinit var fabStacked: ImageButton
    private lateinit var keyRowView: LinearLayout
    private lateinit var helpSheet: MaxHeightScrollView
    private lateinit var barRow: FrameLayout
    private lateinit var pill: LinearLayout
    private lateinit var helpCard: MaxHeightScrollView
    private lateinit var fabInline: ImageButton
    private lateinit var modeButton: ImageButton
    private lateinit var moreButton: ImageButton
    private lateinit var toast: TextView
    private var virtualMouse: VirtualMouseView? = null
    /** The More menu with its View submenu, the options sheet, a dialog: one open at a time. */
    private var menuLayer: FrameLayout? = null
    private var viewMenu: View? = null
    private var optionsLayer: View? = null
    private var onOptionsClosed: (() -> Unit)? = null
    private var dialogLayer: View? = null
    /** What the key row shows now (Mac, Fn, pin, sticky keys), so it is built only on a change. */
    private var keyRowShownFor: List<Any>? = null
    /** What the help shows now (mouse mode, floating), so it is built only on a change. */
    private var helpShownFor: Pair<Boolean, Boolean>? = null
    /** System bar insets: left, top, right, bottom. */
    private var bars = IntArray(4)

    // Session
    private var handle = 0L

    /** Only the foreground viewer with a current picture can keep its own session. */
    internal val visibleSession: Long
        get() = if (resumed && !isFinishing && !isDestroyed && picture.ready) handle else 0L

    /** A session the setups started for this viewer (connect before leaving); used once. */
    private var adopt = 0L
    /** Watch the display beside its owner: no audio, no input (a `Mirror` setup). */
    private var mirror = false
    private var generation = 0
    /** Between onStart and onStop: the session runs. */
    private var resumed = false
    private var surface: android.view.Surface? = null
    private var videoThread: VideoThread? = null
    private var audioThread: AudioThread? = null
    private var eventThread: EventThread? = null
    private var limits = StreamLimits(0, 0, 0, 60)

    // State
    private val canvas = CanvasModel()
    private lateinit var mapper: TouchMapper
    private lateinit var bridge: KeyboardBridge
    private val picture = ViewerPicture()
    private var reconnectAttempts = 0
    /** The reason of the last disconnect while reconnecting, or null. */
    private var reconnectReason: String? = null
    /** The error that ended the session (the Session ended dialog); nothing restarts it. */
    private var ended: String? = null
    /** Extend: every extra screen of the host is in use by another device. */
    private var inUse = false
    private var showBar = true
    private var showHelp = false
    private var keyboardVisible = false
    private var keyboardShownByUs = false
    private var imeBottom = 0
    private var keyRowFn = false
    private var keyRowPin = false
    private var muted = false
    private var rotationLocked = false
    private val freeze = PictureFreeze<Bitmap>(
        releaseInput = ::releaseInput,
        changed = ::onFreezeChanged,
        failed = { showToast(getString(R.string.freeze_failed)) },
    )

    // Extender (mode 3)
    private val isExtender: Boolean get() = role == ROLE_EXTENDER
    /** The host's virtual displays to try in order; the next is used when one is in use. */
    private var candidates: List<DisplayInfo> = emptyList()
    private var candidateIndex = 0
    private var extenderPreset = ExtenderPreset.COMFORTABLE
    /** The orientation the extender screen was made for; the activity stays in it. */
    private var extenderLandscape = true
    /** When the host first refused with "still removing", for the 10 s retry window. */
    private var retryStartedAt: Long? = null
    private var waitingForHost = false
    private val retryRunnable = Runnable { if (resumed) restartSession(fromRetry = true) }

    /** Forget a pending "host still removing the previous screen" wait. */
    private fun clearRetry() {
        main.removeCallbacks(retryRunnable)
        waitingForHost = false
        retryStartedAt = null
    }
    private var savedCanvas: Triple<Float, Float, Float>? = null
    private var mouseButtons = 0
    private var statsFps = 0.0
    private var statsKbps = 0.0
    private var delayMs: Long? = null
    /** The last clipboard text sent or received, so neither side echoes it back. */
    private var lastClipboard: String? = null
    private var backCallback: Any? = null
    /** Bumped whenever the video thread changes, so a dying thread's callbacks are dropped. */
    private var videoGeneration = 0

    private val tickRunnable = Runnable { onTick() }
    private val pingRunnable = object : Runnable {
        override fun run() {
            if (handle != 0L) Native.ping(handle)
            main.postDelayed(this, 1_000)
        }
    }
    private val resetCanvasRunnable = Runnable {
        canvas.reset()
        applyCanvas()
    }

    /** 100 ms after the keyboard opens or closes: center on the cursor, or restore. */
    private val keyboardCanvasRunnable = Runnable {
        if (keyboardVisible) {
            canvas.setView(root.width.toFloat(), (root.height - imeBottom).toFloat().coerceAtLeast(1f))
            canvas.centerOn(mapper.cursorX, mapper.cursorY)
        } else {
            canvas.setView(root.width.toFloat(), root.height.toFloat())
            // Nothing saved (rotated while the keyboard was open): fit the new full view.
            savedCanvas?.let { (x, y, scale) -> canvas.restore(x, y, scale) } ?: canvas.reset()
            savedCanvas = null
        }
        applyCanvas()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        SessionLog.init(this)
        fingerprint = intent.getStringExtra(EXTRA_FINGERPRINT) ?: run {
            finish()
            return
        }
        hostName = intent.getStringExtra(EXTRA_HOST_NAME).orEmpty()
        role = intent.getIntExtra(EXTRA_ROLE, ROLE_STATION)
        displayId = intent.getIntExtra(EXTRA_DISPLAY, 0)
        hostWidth = intent.getIntExtra(EXTRA_WIDTH, 1920).coerceAtLeast(1)
        hostHeight = intent.getIntExtra(EXTRA_HEIGHT, 1080).coerceAtLeast(1)
        synthetic = intent.getBooleanExtra(EXTRA_SYNTHETIC, false)
        mirror = intent.getBooleanExtra(EXTRA_MIRROR, false)
        // A recreated activity never takes the handle again: its session was stopped on pause.
        if (savedInstanceState == null) adopt = intent.getLongExtra(EXTRA_ADOPT, 0L)
        if (role == ROLE_EXTENDER) {
            val ids = intent.getIntArrayExtra(EXTRA_CANDIDATE_IDS) ?: intArrayOf()
            val widths = intent.getIntArrayExtra(EXTRA_CANDIDATE_WIDTHS) ?: intArrayOf()
            val heights = intent.getIntArrayExtra(EXTRA_CANDIDATE_HEIGHTS) ?: intArrayOf()
            candidates = ids.indices.map { i ->
                DisplayInfo(ids[i], "", widths.getOrElse(i) { 1920 }, heights.getOrElse(i) { 1080 }, 60, true)
            }.ifEmpty { listOf(DisplayInfo(displayId, "", hostWidth, hostHeight, 60, true)) }
            candidateIndex = candidates.indexOfFirst { it.id == displayId }.coerceAtLeast(0)
        }

        prefs = ViewerPrefs(this)
        settings = prefs.load()
        macOverride = prefs.macHost(fingerprint)
        if (role == ROLE_EXTENDER) {
            ExtenderPreset.parse(intent.getStringExtra(EXTRA_EXTEND_SIZE))?.let { prefs.setExtenderPreset(fingerprint, it) }
            extenderPreset = prefs.extenderPreset(fingerprint)
            // The virtual display's size is fixed when it is made: keep this orientation.
            extenderLandscape = resources.configuration.orientation != Configuration.ORIENTATION_PORTRAIT
            requestedOrientation = extenderOrientation()
            val (w, h) = extenderSize()
            hostWidth = w
            hostHeight = h
        }
        canvas.setHost(hostWidth, hostHeight)
        canvas.scaleMode = settings.scaleMode
        canvas.customPercent = settings.customPercent

        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        // Immersive mode uses the whole screen, cutout included.
        window.attributes = window.attributes.apply {
            layoutInDisplayCutoutMode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
            } else {
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
            }
        }
        mapper = TouchMapper(mouseSink, canvas, GestureConfig(resources.displayMetrics.density)) { applyCanvas() }
        mapper.mouseMode = settings.mouseMode
        mapper.setCursor(hostWidth / 2f, hostHeight / 2f)
        bridge = KeyboardBridge(keySink) { render() }
        setContentView(buildLayout())
        registerBack()
        render()
    }

    /**
     * The session runs while the viewer is visible (started), not only while it is in front:
     * the quick menu over it is translucent, so the viewer is paused but keeps its host.
     */
    override fun onStart() {
        super.onStart()
        current = java.lang.ref.WeakReference(this)
        resumed = true
        if (!mirror) clipboard()?.addPrimaryClipChangedListener(clipListener)
        if (ended == null && !inUse) startSession()
        main.postDelayed(pingRunnable, 1_000)
    }

    override fun onResume() {
        super.onResume()
        goImmersive()
    }

    override fun onPause() {
        // Nothing held down stays pressed on the host while another window has the input.
        releaseInput()
        freeze.clear()
        super.onPause()
    }

    override fun onStop() {
        resumed = false
        main.removeCallbacks(pingRunnable)
        clearRetry()
        if (!mirror) clipboard()?.removePrimaryClipChangedListener(clipListener)
        stopSession()
        super.onStop()
    }

    override fun onDestroy() {
        if (current?.get() === this) current = null
        // A handed-over session this viewer never showed.
        val unused = adopt
        adopt = 0L
        if (unused != 0L) Background.execute { Native.stop(unused) }
        main.removeCallbacksAndMessages(null)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            (backCallback as? OnBackInvokedCallback)?.let { onBackInvokedDispatcher.unregisterOnBackInvokedCallback(it) }
        }
        super.onDestroy()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus) releaseInput()
        if (hasFocus) {
            goImmersive()
            // Android lets an app read the clipboard only while it has focus.
            sendClipboard()
        }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        savedCanvas = null
        // RustDesk recomputes the view 200 ms after a rotation.
        main.removeCallbacks(resetCanvasRunnable)
        main.postDelayed(resetCanvasRunnable, 200)
    }

    // Session

    private fun startSession() {
        val gen = ++generation
        val (longSide, shortSide) = screenSize()
        limits = settings.limits(longSide, shortSide, refreshRate().roundToInt())
        if (isExtender) {
            // The host makes the extra screen at exactly this size (at 1x).
            val (w, h) = extenderSize()
            if (w != hostWidth || h != hostHeight) setHostSize(w, h)
            limits = limits.copy(maxWidth = w, maxHeight = h)
        }
        render()
        val l = limits
        // An extender never takes the host's audio, so the session is never activated; nor a mirror.
        val audio = !isExtender && !mirror
        val adopted = adopt
        adopt = 0L
        Background.run({
            if (adopted != 0L) return@run adopted
            Background.ensureOpen(this)
            Native.start(fingerprint, role, displayId, l.maxWidth, l.maxHeight, l.kbps, l.fps, synthetic, true, audio, mirror)
        }) { result ->
            result.onSuccess { h ->
                if (gen != generation || !resumed) {
                    Background.execute { Native.stop(h) }
                    return@onSuccess
                }
                handle = h
                Log.i(TAG, "session $h: display $displayId ${hostWidth}x$hostHeight, limits $l, synthetic=$synthetic")
                SessionLog.line(
                    "session $h start: role ${if (isExtender) "extender" else "station"}, display $displayId " +
                        "${hostWidth}x$hostHeight, limits $l",
                )
                eventThread = EventThread(h) { event -> main.post { onEvent(h, event) } }.also { it.start() }
                if (audio && !muted) audioThread = AudioThread(h).also { it.start() }
                startVideo()
            }.onFailure {
                if (gen == generation) endWithError(getString(R.string.start_failed, it.readable()))
            }
        }
    }

    private fun stopSession() {
        main.removeCallbacks(retryRunnable)
        generation++
        clearPicture(disconnected = true)
        lastClipboard = null
        val h = handle
        handle = 0
        eventThread?.quit()
        audioThread?.quit()
        eventThread = null
        audioThread = null
        // The video thread polls every 20 ms, so this join is short; it releases the
        // decoder while the surface is still valid.
        videoThread?.let {
            it.quit()
            it.join(500)
        }
        videoThread = null
        if (h != 0L) Background.execute { Native.stop(h) }
    }

    /**
     * A new display or new limits: the stream is subscribed again from scratch. A display
     * change is applied only after the old session stopped, so no input goes to it.
     */
    private fun restartSession(newDisplay: DisplayInfo? = null, fromRetry: Boolean = false) {
        stopSession()
        // Only the retry timer keeps the wait going; any other restart starts afresh.
        if (!fromRetry) clearRetry()
        if (newDisplay != null && newDisplay.id != displayId) {
            displayId = newDisplay.id
            // An extender's virtual display is not the mode 1 choice, and its size comes
            // from the extender preset (startSession), not from the host's nominal size.
            if (!isExtender) {
                Background.execute { Native.setLastDisplay(fingerprint, newDisplay.id) }
                setHostSize(newDisplay.width, newDisplay.height)
            }
        }
        reconnectReason = null
        inUse = false
        if (resumed && ended == null) startSession()
        render()
    }

    private fun startVideo() {
        val h = handle
        if (h == 0L || videoThread?.isAlive == true) return
        if (!synthetic && surface == null) return
        val (longSide, shortSide) = screenSize()
        val fitted = fitWithin(hostWidth, hostHeight, longSide, shortSide)
        videoThread = VideoThread(
            handle = h,
            displayId = displayId,
            surface = surface,
            width = hostWidth,
            height = hostHeight,
            fallbackWidth = fitted.first,
            fallbackHeight = fitted.second,
            fps = limits.fps,
            synthetic = synthetic,
            picture = picture.Decoder(),
            listener = videoListener(h, ++videoGeneration),
        ).also { it.start() }
    }

    /** Callbacks of the video thread for session [h]; ignored once that session is gone. */
    private fun videoListener(h: Long, generation: Int) = object : VideoThread.Listener {
        fun current() = h == handle && generation == videoGeneration

        override fun onVideoSize(width: Int, height: Int) {
            main.post {
                if (!current()) return@post
                videoWidth = width
                videoHeight = height
                surfaceView.holder.setFixedSize(width, height)
            }
        }

        override fun onFirstFrame(receivedUs: Long) {
            main.post {
                if (!current()) return@post
                picture.onDisplayed(receivedUs)
                if (picture.ready) {
                    sendClipboard()
                    render()
                }
            }
        }

        override fun onDecoderReset() {
            main.post {
                if (!current()) return@post
                clearPicture(disconnected = false)
                render()
            }
        }

        override fun onDecoderError(message: String) {
            main.post { if (current()) endWithError(getString(R.string.start_failed, message)) }
        }
    }

    private fun clearPicture(disconnected: Boolean) {
        // Release a drag or held shortcut before closing the input gate. Invalidate
        // the picture before clearing Freeze so its callback cannot reopen that gate.
        releaseInput()
        picture.reset(disconnected)
        keyInput.bridge = null
        freeze.clear()
        if (keyboardVisible || keyboardShownByUs) closeKeyboard()
    }

    private fun onEvent(h: Long, event: JSONObject) {
        if (h != handle) return
        // Everything but clipboard contents goes to the session log (stats every second).
        val type = event.optString("type")
        if (type != "clipboard_text") SessionLog.line("event $event")
        when (event.optString("type")) {
            "connected" -> {
                picture.onConnected()
                reconnectAttempts = 0
                reconnectReason = null
                event.optString("host").takeIf { it.isNotBlank() }?.let { hostName = it }
                sendClipboard()
                render()
            }
            "disconnected" -> {
                clearPicture(disconnected = true)
                reconnectAttempts++
                val reason = event.optString("reason")
                // A host that refuses this device never takes it back: end, do not loop.
                when (Refusal.classify(reason)) {
                    Refusal.Kind.HOST_DOES_NOT_TRUST_US -> endWithError(getString(R.string.refused_untrusted, hostTitle()))
                    Refusal.Kind.HOST_KEY_CHANGED -> endWithError(getString(R.string.refused_host_key, hostTitle()))
                    null -> {
                        reconnectReason = reason
                        render()
                    }
                }
            }
            "capabilities" -> {
                displays = event.optJSONArray("displays")?.let { DisplayInfo.parseList(it) }.orEmpty()
                val ours = displays.firstOrNull { it.id == displayId }.takeUnless { isExtender }
                if (ours != null && ours.width > 0 && ours.height > 0 &&
                    (ours.width != hostWidth || ours.height != hostHeight)
                ) {
                    setHostSize(ours.width, ours.height)
                }
            }
            "subscribed" -> if (event.optBoolean("ok")) {
                retryStartedAt = null
                if (waitingForHost) {
                    waitingForHost = false
                    render()
                }
            } else if (isExtender) {
                onExtenderRefused(event.optString("reason"))
            } else {
                endWithError(getString(R.string.refused, hostTitle(), event.optString("reason")))
            }
            "host_error" -> showToast(getString(R.string.host_error, event.optString("code"), event.optString("text")))
            "stats" -> {
                statsFps = event.optDouble("fps")
                statsKbps = event.optDouble("kbps")
                renderMonitor()
            }
            "pong" -> {
                delayMs = event.optLong("rtt_us") / 1000
                renderMonitor()
            }
            "clipboard_text" -> receiveClipboard(event.optString("text"))
        }
    }

    /**
     * The extender's subscription was refused: another device's screen means the next
     * virtual display; a host still removing the previous screen means asking again for
     * up to 10 s.
     */
    private fun onExtenderRefused(reason: String) {
        when (Extender.classify(reason)) {
            Extender.Refusal.IN_USE -> if (candidateIndex + 1 < candidates.size) {
                candidateIndex++
                restartSession(candidates[candidateIndex])
            } else {
                endInUse()
            }
            Extender.Refusal.RETRY -> {
                val now = android.os.SystemClock.uptimeMillis()
                val started = retryStartedAt ?: now.also { retryStartedAt = it }
                if (now - started < Extender.RETRY_WINDOW_MS) {
                    // Close the refused connection and its decoder during the wait.
                    stopSession()
                    waitingForHost = true
                    render()
                    main.postDelayed(retryRunnable, Extender.RETRY_DELAY_MS)
                } else {
                    endWithError(getString(R.string.refused, hostTitle(), reason))
                }
            }
            Extender.Refusal.OTHER -> endWithError(getString(R.string.refused, hostTitle(), reason))
        }
    }

    /**
     * An error the session cannot get past: close it (no reconnect loop, no decoder) and
     * show the Session ended dialog, whose OK leaves the viewer.
     */
    private fun endWithError(message: String) {
        if (ended != null) return
        stopSession()
        clearRetry()
        ended = message
        reconnectReason = null
        closeKeyboard()
        showEnded()
        render()
    }

    /** Every extra screen of the host is taken: the session stops and says so. */
    private fun endInUse() {
        stopSession()
        clearRetry()
        inUse = true
        reconnectReason = null
        closeOpenWindows()
        render()
    }

    /** The extra screen's size for the locked orientation and the chosen preset. */
    private fun extenderSize(): Pair<Int, Int> {
        val (longSide, shortSide) = screenSize()
        return if (extenderLandscape) {
            Extender.size(longSide, shortSide, extenderPreset)
        } else {
            Extender.size(shortSide, longSide, extenderPreset)
        }
    }

    private fun extenderOrientation(): Int = if (extenderLandscape) {
        ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
    } else {
        ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
    }

    /** Turn the extra screen: the host makes a new one with width and height swapped. */
    private fun rotateExtender() {
        extenderLandscape = !extenderLandscape
        requestedOrientation = extenderOrientation()
        restartSession()
    }

    private fun setHostSize(width: Int, height: Int) {
        // A still with the previous aspect ratio may expose live video at the edges.
        freeze.clear()
        hostWidth = width
        hostHeight = height
        canvas.setHost(width, height)
        sizeSurface()
        canvas.reset()
        mapper.setCursor(width / 2f, height / 2f)
        applyCanvas()
    }

    // Surface

    override fun surfaceCreated(holder: SurfaceHolder) {
        surface = holder.surface
        startVideo()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        clearPicture(disconnected = false)
        // The decoder renders into this surface: stop it before the surface goes.
        videoThread?.let {
            it.quit()
            it.join(1_000)
        }
        videoThread = null
        videoGeneration++
        surface = null
        render()
    }

    // Freeze only this device's picture. The decoder keeps presenting to its
    // surface underneath, so Resume shows the latest frame even on an idle host.
    private val audioOn: Boolean get() = !isExtender && !mirror && !muted

    private fun freezePicture() {
        val source = surface
        if (source == null || !source.isValid || !picture.ready || videoWidth <= 0 || videoHeight <= 0) {
            showToast(getString(R.string.freeze_failed))
            return
        }
        // A single, in-memory copy from our video surface, never the whole
        // window. Bound ARGB storage to 16 MiB even on 4K hosts.
        val (w, h) = fitWithin(videoWidth, videoHeight, 2560, 1600)
        freeze.freeze { current, complete ->
            Background.execute {
                if (!current()) return@execute
                try {
                    val still = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
                    if (!current()) return@execute
                    PixelCopy.request(source, still, { result ->
                        complete(if (result == PixelCopy.SUCCESS) still else null)
                    }, main)
                } catch (_: RuntimeException) {
                    // A destroyed surface can also fail before a copy is queued.
                    main.post { complete(null) }
                } catch (_: OutOfMemoryError) {
                    main.post { complete(null) }
                }
            }
        }
    }

    private fun onFreezeChanged() {
        val active = freeze.active
        val pending = active && freeze.frame == null
        frozenPicture.setImageBitmap(freeze.frame)
        frozenPicture.visibility = if (freeze.frame != null) View.VISIBLE else View.GONE
        if (freeze.frame != null) {
            frozenPicture.layoutParams = FrameLayout.LayoutParams(surfaceView.layoutParams as FrameLayout.LayoutParams)
            applyCanvasTo(frozenPicture)
        }
        freezeStatus.setText(if (pending) R.string.freeze_pending else R.string.freeze_frozen)
        freezeAudio.visibility = if (audioOn) View.VISIBLE else View.GONE
        resumeButton.setText(if (pending) R.string.cancel else R.string.freeze_resume)
        freezeBar.visibility = if (active) View.VISIBLE else View.GONE
        render()
    }

    // Canvas

    /** The surface is laid out at the host's size and scaled and moved by the canvas. */
    @SuppressLint("RtlHardcoded")
    private fun sizeSurface() {
        // LEFT, not START: the canvas puts x = 0 at the left edge, also in RTL locales.
        surfaceView.layoutParams = FrameLayout.LayoutParams(hostWidth, hostHeight, Gravity.TOP or Gravity.LEFT)
    }

    private fun applyCanvas() {
        applyCanvasTo(surfaceView)
        if (freeze.frame != null) applyCanvasTo(frozenPicture)
    }

    private fun applyCanvasTo(view: View) {
        view.pivotX = 0f
        view.pivotY = 0f
        view.scaleX = canvas.scale
        view.scaleY = canvas.scale
        view.translationX = canvas.x
        view.translationY = canvas.y
    }

    private fun onRootSize(width: Int, height: Int) {
        if (width == 0 || height == 0) return
        root.post { render() }
        val first = canvas.viewWidth == 0f
        // A rotation makes the placement saved for the keyboard meaningless.
        savedCanvas = null
        canvas.setView(width.toFloat(), (height - if (keyboardVisible) imeBottom else 0).toFloat())
        if (first) {
            canvas.reset()
            applyCanvas()
        } else {
            main.removeCallbacks(resetCanvasRunnable)
            main.postDelayed(resetCanvasRunnable, 200)
        }
    }

    /**
     * RustDesk `model.dart` 2798-2831: when the keyboard opens, remember the canvas and,
     * 100 ms later, center on the cursor in the space left; when it closes, restore.
     */
    private fun onKeyboardChanged(visible: Boolean) {
        if (visible == keyboardVisible) return
        keyboardVisible = visible
        main.removeCallbacks(keyboardCanvasRunnable)
        if (visible) {
            savedCanvas = Triple(canvas.x, canvas.y, canvas.scale)
            showBar = false
        } else {
            keyboardShownByUs = false
        }
        main.postDelayed(keyboardCanvasRunnable, 100)
        render()
    }

    // Input

    private val allowRemoteInput: Boolean get() = handle != 0L && picture.ready && !mirror && !freeze.active

    /** What reaches the host, after [mouseSink] applied the local settings. */
    private val hostMouse = object : MouseSink {
        override fun move(x: Int, y: Int) {
            if (allowRemoteInput) Native.mousePosition(handle, displayId, x, y, hostWidth, hostHeight)
        }

        override fun button(button: Int, pressed: Boolean) {
            if (allowRemoteInput) Native.mouseButton(handle, displayId, button, pressed)
        }

        override fun scroll(amount: Int, horizontal: Boolean) {
            if (allowRemoteInput) Native.scroll(handle, displayId, amount, horizontal)
        }
    }

    /** Swap and reverse-wheel applied; each release goes to the button its press went to. */
    private val mouseSink = MouseOutput(hostMouse, { settings.swapButtons }, { settings.reverseWheel })

    private val keySink = object : KeySink {
        override fun key(vk: Int, down: Boolean, modifiers: Int) {
            if (allowRemoteInput) Native.key(handle, displayId, vk, down, modifiers)
        }

        override fun text(text: String) {
            if (allowRemoteInput) Native.text(handle, displayId, text)
        }
    }

    private fun onTouch(e: MotionEvent): Boolean {
        if (freeze.active || !picture.ready) return true
        if (e.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE) return onMouseEvent(e)
        val t = e.eventTime
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> mapper.onDown(e.x, e.y, t)
            MotionEvent.ACTION_POINTER_DOWN -> {
                val (cx, cy, span) = focus(e, -1)
                mapper.onPointerDown(e.pointerCount, cx, cy, span)
            }
            MotionEvent.ACTION_MOVE -> {
                val (cx, cy, span) = focus(e, -1)
                mapper.onMove(e.getX(0), e.getY(0), cx, cy, span, t)
            }
            MotionEvent.ACTION_POINTER_UP -> {
                val (cx, cy, span) = focus(e, e.actionIndex)
                mapper.onPointerUp(e.pointerCount - 1, cx, cy, span)
            }
            MotionEvent.ACTION_UP -> mapper.onUp(e.x, e.y, t)
            MotionEvent.ACTION_CANCEL -> mapper.onCancel()
        }
        scheduleTick()
        return true
    }

    /** Centroid and mean distance from it of the pointers, leaving out [skip] (or none for -1). */
    private fun focus(e: MotionEvent, skip: Int): Triple<Float, Float, Float> {
        var sx = 0f
        var sy = 0f
        var n = 0
        for (i in 0 until e.pointerCount) {
            if (i == skip) continue
            sx += e.getX(i)
            sy += e.getY(i)
            n++
        }
        if (n == 0) return Triple(e.x, e.y, 0f)
        val cx = sx / n
        val cy = sy / n
        var span = 0f
        for (i in 0 until e.pointerCount) {
            if (i == skip) continue
            span += hypot(e.getX(i) - cx, e.getY(i) - cy)
        }
        return Triple(cx, cy, span / n)
    }

    /** Timers of the gesture layer (single tap after the double-tap window, long press). */
    private fun scheduleTick() {
        main.removeCallbacks(tickRunnable)
        val deadline = mapper.nextDeadline() ?: return
        main.postDelayed(tickRunnable, (deadline - android.os.SystemClock.uptimeMillis()).coerceAtLeast(0))
    }

    private fun onTick() {
        mapper.tick(android.os.SystemClock.uptimeMillis())
        scheduleTick()
    }

    /**
     * A hardware mouse bypasses the gesture layer (RustDesk `remote_page.dart` 569): its
     * position maps through the canvas, buttons follow the button state, the wheel turns.
     */
    private fun onMouseEvent(e: MotionEvent): Boolean {
        if (freeze.active || !picture.ready) return true
        if (e.actionMasked == MotionEvent.ACTION_CANCEL) {
            releaseMouseButtons()
            return true
        }
        if (e.actionMasked == MotionEvent.ACTION_SCROLL) {
            val v = e.getAxisValue(MotionEvent.AXIS_VSCROLL)
            val h = e.getAxisValue(MotionEvent.AXIS_HSCROLL)
            if (v != 0f) mouseSink.scroll((v * 120).roundToInt(), false)
            if (h != 0f) mouseSink.scroll((h * 120).roundToInt(), true)
            return true
        }
        mapper.setCursor(canvas.hostX(e.x), canvas.hostY(e.y))
        mouseSink.move(mapper.cursorX.toInt(), mapper.cursorY.toInt())
        val buttons = e.buttonState
        for ((mask, button) in MOUSE_BUTTONS) {
            val now = buttons and mask != 0
            if (now != (mouseButtons and mask != 0)) mouseSink.button(button, now)
        }
        mouseButtons = buttons
        return true
    }

    private fun releaseMouseButtons() {
        for ((mask, button) in MOUSE_BUTTONS) {
            if (mouseButtons and mask != 0) mouseSink.button(button, false)
        }
        mouseButtons = 0
    }

    /**
     * Let go of everything held on the host: a touch drag, hardware mouse buttons, the
     * virtual mouse and keys. Called when focus goes and before the session stops.
     */
    private fun releaseInput() {
        main.removeCallbacks(tickRunnable)
        mapper.onCancel()
        releaseMouseButtons()
        virtualMouse?.releaseButtons()
        mouseSink.releaseAll()
        bridge.releaseAll()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val code = event.keyCode
        // Below Android 13 back arrives as a key; newer versions use OnBackInvokedCallback.
        if (code == KeyEvent.KEYCODE_BACK && Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            if (event.source and InputDevice.SOURCE_MOUSE == InputDevice.SOURCE_MOUSE) return true
            if (event.action == KeyEvent.ACTION_UP && !event.isCanceled) handleBack()
            return true
        }
        val system = code == KeyEvent.KEYCODE_BACK ||
            code == KeyEvent.KEYCODE_VOLUME_UP ||
            code == KeyEvent.KEYCODE_VOLUME_DOWN ||
            code == KeyEvent.KEYCODE_VOLUME_MUTE
        if (!system && allowRemoteInput && keyInput.handleKey(event)) return true
        return super.dispatchKeyEvent(event)
    }

    // Back

    private fun registerBack() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val callback = OnBackInvokedCallback { handleBack() }
            onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, callback)
            backCallback = callback
        }
    }

    /**
     * The system closes the keyboard first. Then back closes the open window (the View
     * submenu, the More menu, the options sheet, a dialog), then the help; after a session
     * ended it leaves; otherwise it asks before disconnecting.
     */
    private fun handleBack() {
        when {
            viewMenu != null -> closeViewMenu()
            menuLayer != null -> closeMore()
            optionsLayer != null -> closeOptions()
            dialogLayer != null && ended == null -> closeDialog()
            ended != null || inUse || !picture.ready -> finish()
            showHelp -> {
                showHelp = false
                render()
            }
            else -> confirmDisconnect()
        }
    }

    private fun confirmDisconnect() {
        if (gone()) return
        showDialog(
            getString(R.string.disconnect_title, hostLabel()),
            null,
            R.color.ec_scrim_dim,
            ui.dialogButton(getString(R.string.cancel)) { closeDialog() },
            ui.dialogButton(getString(R.string.tb_disconnect), danger = true) { finish() },
        )
    }

    /** The error that ended the session: OK leaves the viewer. */
    private fun showEnded() {
        val message = ended ?: return
        showDialog(
            getString(R.string.session_ended),
            message,
            R.color.ec_scrim_ended,
            ui.dialogButton(getString(R.string.ok), filled = true) { finish() },
        )
    }

    private fun gone() = isFinishing || isDestroyed

    private fun hostLabel(): String = hostName.ifBlank { getString(R.string.the_host) }

    /** [hostLabel] at the start of a sentence. */
    private fun hostTitle(): String = hostLabel().replaceFirstChar { it.uppercase() }

    // Layout

    private val tablet: Boolean get() = resources.configuration.smallestScreenWidthDp >= 600

    /** Wide enough for the help as a floating card beside the round button. */
    private val wide: Boolean get() = root.width >= ui.dp(600)

    private val portrait: Boolean get() = root.height > root.width

    private val fabSize: Int get() = if (tablet) 60 else 56

    // LEFT on purpose for the surface: the canvas transform is measured from the left edge.
    @SuppressLint("ClickableViewAccessibility", "RtlHardcoded")
    private fun buildLayout(): View {
        ui = Ui(this)
        root = FrameLayout(this).apply { setBackgroundColor(ui.color(R.color.ec_viewer_bg)) }
        surfaceView = SurfaceView(this).apply { holder.addCallback(this@ViewerActivity) }
        root.addView(surfaceView, FrameLayout.LayoutParams(hostWidth, hostHeight, Gravity.TOP or Gravity.LEFT))
        frozenPicture = ImageView(this).apply {
            scaleType = ImageView.ScaleType.FIT_XY
            visibility = View.GONE
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        root.addView(frozenPicture)
        // No pointer of our own: the host draws its normal cursor into the video, in both
        // modes and on an extender screen (this app never asks for a client-side cursor).
        root.setOnTouchListener { _, e -> onTouch(e) }
        root.setOnGenericMotionListener { _, e ->
            if (e.isFromSource(InputDevice.SOURCE_MOUSE)) onMouseEvent(e) else false
        }
        root.addOnLayoutChangeListener { _, l, t, r, b, oldL, oldT, oldR, oldB ->
            if (r - l != oldR - oldL || b - t != oldB - oldT) onRootSize(r - l, b - t)
        }

        keyInput = KeyInputView(this).apply {
            alpha = 0f
        }
        if (!mirror) root.addView(keyInput, FrameLayout.LayoutParams(1, 1, Gravity.TOP or Gravity.START))

        monitor = buildMonitor()
        root.addView(
            monitor,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP or Gravity.END),
        )

        stateLayer = buildStateLayer()
        root.addView(stateLayer, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))

        // Bottom up: the bar row (pill, floating help card, round button beside them), the
        // help sheet of a narrow screen, the key row, and the round button above them.
        bottom = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        fabRow = FrameLayout(this)
        fabStacked = ui.roundButton(fabSize) { onFab() }
        fabRow.addView(fabStacked)
        bottom.addView(fabRow, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        keyRowView = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = topBorder(R.color.ec_bg)
            isClickable = true
        }
        bottom.addView(keyRowView, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        // The gesture help takes the bar's place: a sheet on a narrow screen...
        helpSheet = MaxHeightScrollView(this).apply {
            background = GradientDrawable().apply {
                setColor(ui.color(R.color.ec_bg))
                setStroke(ui.dp(1), ui.color(R.color.ec_border))
                val r = ui.dpf(20)
                cornerRadii = floatArrayOf(r, r, r, r, 0f, 0f, 0f, 0f)
            }
            isClickable = true
            visibility = View.GONE
        }
        bottom.addView(helpSheet, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        barRow = FrameLayout(this)
        pill = buildBar()
        barRow.addView(pill, FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.START or Gravity.BOTTOM))
        freezeBar = buildFreezeBar()
        barRow.addView(freezeBar, FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.WRAP_CONTENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
            Gravity.CENTER_HORIZONTAL or Gravity.BOTTOM,
        ).apply { setMargins(ui.dp(12), 0, ui.dp(12), ui.dp(16)) })
        // ...and a floating card where it fits.
        helpCard = MaxHeightScrollView(this).apply {
            background = ui.rounded(ui.color(R.color.ec_panel_bg), 20, ui.color(R.color.ec_border))
            clipToOutline = true
            isClickable = true
            visibility = View.GONE
        }
        barRow.addView(helpCard, FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.START or Gravity.BOTTOM))
        fabInline = ui.roundButton(fabSize) { onFab() }
        barRow.addView(fabInline, FrameLayout.LayoutParams(ui.dp(fabSize), ui.dp(fabSize), Gravity.END or Gravity.BOTTOM))
        bottom.addView(barRow, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        root.addView(
            bottom,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM),
        )

        toast = ui.text(sp = 15f, color = R.color.ec_toast_text).apply {
            background = ui.rounded(ui.color(R.color.ec_toast_bg), 12)
            setPadding(ui.dp(16), ui.dp(14), ui.dp(16), ui.dp(14))
            setLineSpacing(ui.dpf(6), 1f)
            elevation = ui.dpf(10)
            visibility = View.GONE
        }
        root.addView(
            toast,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL)
                .apply { setMargins(ui.dp(16), 0, ui.dp(16), ui.dp(96)) },
        )

        root.setOnApplyWindowInsetsListener { _, insets ->
            val (l, t, r, b) = systemBarInsets(insets)
            bars = intArrayOf(l, t, r, b)
            var ime = 0
            var imeShown = keyboardShownByUs
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                ime = insets.getInsets(WindowInsets.Type.ime()).bottom
                imeShown = insets.isVisible(WindowInsets.Type.ime())
            }
            imeBottom = ime
            (bottom.layoutParams as FrameLayout.LayoutParams).setMargins(l, 0, r, ime)
            bottom.requestLayout()
            if (!mirror) onKeyboardChanged(imeShown)
            render()
            insets
        }
        return root
    }

    /** A fill with a 1 dp top border (the key row). */
    private fun topBorder(fill: Int) = android.graphics.drawable.LayerDrawable(
        arrayOf(ColorDrawable(ui.color(R.color.ec_border)), ColorDrawable(ui.color(fill))),
    ).apply { setLayerInset(1, 0, ui.dp(1), 0, 0) }

    /** The gesture guide moves into More on narrow screens to keep 48 dp targets. */
    private fun buildBar(): LinearLayout {
        val bar = ui.pill()
        fun add(view: View) {
            if (bar.childCount > 0) (view.layoutParams as? LinearLayout.LayoutParams)?.leftMargin = ui.dp(2)
            bar.addView(view)
        }
        add(ui.pillButton(R.drawable.ec_ic_close, getString(R.string.tb_disconnect)) { finish() })
        add(ui.pillButton(R.drawable.ec_ic_desktop, getString(R.string.options)) { showOptions() })
        if (!mirror) add(ui.pillButton(R.drawable.ec_ic_keyboard, getString(R.string.tb_keyboard)) { openKeyboard() })
        if (!synthetic) add(ui.pillButton(R.drawable.ec_ic_freeze, getString(R.string.freeze_picture)) {
            freezePicture()
        }.apply { tooltipText = contentDescription })
        modeButton = ui.pillButton(R.drawable.ec_ic_touch, getString(R.string.touch_help)) { toggleHelp() }
        add(modeButton)
        moreButton = ui.pillButton(R.drawable.ec_ic_more, getString(R.string.more)) { showMore() }
        add(moreButton)
        bar.addView(ui.pillDivider())
        bar.addView(ui.pillButton(R.drawable.ec_ic_chevron_down, getString(R.string.hide_bar)) {
            showBar = false
            render()
        })
        return bar
    }

    /** While frozen the only action over the picture is to go live again. */
    private fun buildFreezeBar() = ui.pill().apply {
        visibility = View.GONE
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        val labels = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(ui.dp(14), ui.dp(4), ui.dp(14), ui.dp(4))
            freezeStatus = ui.text(sp = 15f, weight = 600)
            freezeAudio = ui.text(getString(R.string.freeze_audio), 13f, color = R.color.ec_text_secondary)
            addView(freezeStatus)
            addView(freezeAudio)
        }
        addView(labels, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        resumeButton = ui.dialogButton(getString(R.string.freeze_resume), filled = true) { freeze.clear() }.apply {
            background = ui.ripple(ui.rounded(ui.color(R.color.ec_accent), 24), onLight = true)
            isFocusable = true
        }
        addView(resumeButton)
    }

    /** The round button: closes the keyboard, then the help, else shows or hides the bar. */
    private fun onFab() {
        when {
            keyboardVisible -> closeKeyboard()
            showHelp -> showHelp = false
            else -> showBar = !showBar
        }
        render()
    }

    private fun openKeyboard() {
        val imm = getSystemService(InputMethodManager::class.java) ?: return
        keyboardShownByUs = true
        showBar = false
        keyInput.requestFocus()
        keyInput.post {
            if (allowRemoteInput && keyboardShownByUs) imm.showSoftInput(keyInput, InputMethodManager.SHOW_IMPLICIT)
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) onKeyboardChanged(true)
        render()
    }

    private fun closeKeyboard() {
        if (mirror) return
        keyboardShownByUs = false
        val imm = getSystemService(InputMethodManager::class.java) ?: return
        imm.hideSoftInputFromWindow(keyInput.windowToken, 0)
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) onKeyboardChanged(false)
    }

    // Quality monitor

    private fun buildMonitor(): LinearLayout {
        val size = if (tablet) 12f else 11f
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            background = ui.rounded(ui.color(R.color.ec_monitor_bg), 10)
            val (h, v) = if (tablet) 12 to 10 else 10 to 8
            setPadding(ui.dp(h), ui.dp(v), ui.dp(h), ui.dp(v))
            contentDescription = getString(R.string.quality_monitor_label)
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
        }
        val keys = ui.text(
            listOf(R.string.mon_speed, R.string.mon_fps, R.string.mon_delay, R.string.mon_target, R.string.mon_codec)
                .joinToString("\n") { getString(it) },
            size,
            color = R.color.ec_muted,
            mono = true,
        ).apply { setLineSpacing(ui.dpf(if (tablet) 3 else 2), 1f) }
        monitorValues = ui.text(sp = size, mono = true).apply { setLineSpacing(ui.dpf(if (tablet) 3 else 2), 1f) }
        box.addView(keys)
        box.addView(monitorValues, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            leftMargin = ui.dp(if (tablet) 14 else 12)
        })
        return box
    }

    private fun renderMonitor() {
        if (!::monitor.isInitialized) return
        val show = settings.showQualityMonitor && picture.ready && ended == null && !inUse && !freeze.active
        monitor.visibility = if (show) View.VISIBLE else View.GONE
        if (!show) return
        val target = if (limits.kbps == 0) getString(R.string.no_cap) else getString(R.string.mbps, limits.kbps / 1000.0)
        monitorValues.text = listOf(
            getString(R.string.mbps, statsKbps / 1000.0),
            statsFps.roundToInt().toString(),
            delayMs?.let { getString(R.string.ms, it) } ?: "…",
            target,
            if (synthetic) getString(R.string.codec_synthetic) else getString(R.string.codec_hevc),
        ).joinToString("\n")
        val m = if (tablet) 16 else 12
        (monitor.layoutParams as FrameLayout.LayoutParams).setMargins(0, ui.dp(if (tablet) 16 else 14) + bars[1], ui.dp(m) + bars[2], 0)
    }

    // Connecting, reconnecting, waiting for the main screen or an extra display.

    private fun buildStateLayer(): FrameLayout {
        val layer = FrameLayout(this).apply {
            isClickable = true
            visibility = View.GONE
        }
        stateCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(ui.dp(16), ui.dp(18), ui.dp(16), ui.dp(18))
        }
        stateSpinner = SpinnerView(this, ui.color(R.color.ec_border_strong), ui.color(R.color.ec_accent), 3f)
        stateCard.addView(stateSpinner, LinearLayout.LayoutParams(ui.dp(28), ui.dp(28)))
        stateIcon = ui.icon(R.drawable.ec_ic_warning, 28, R.color.ec_warning_icon)
        stateCard.addView(stateIcon)
        stateTitle = ui.text(sp = 15f, weight = 500).apply {
            gravity = Gravity.CENTER
            setLineSpacing(ui.dpf(6), 1f)
            maxWidth = ui.dp(360)
        }
        stateCard.addView(stateTitle, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = ui.dp(10)
        })
        stateDetail = ui.text(sp = 13f, color = R.color.ec_muted).apply {
            gravity = Gravity.CENTER
            setLineSpacing(ui.dpf(5), 1f)
            maxWidth = ui.dp(360)
        }
        stateCard.addView(stateDetail, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = ui.dp(10)
        })
        val back = ui.primaryButton(getString(R.string.back_to_computers), 48) { finish() }.apply {
            isFocusable = true
        }
        stateCard.addView(back, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = ui.dp(18)
        })
        // Keep the exit reachable with large text, in landscape and on long network errors.
        layer.addView(
            ScrollView(this).apply { addView(stateCard) },
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.CENTER)
                .apply { setMargins(ui.dp(16), 0, ui.dp(16), 0) },
        )
        return layer
    }

    /** One state: [boxed] draws the card, [dim] shows the picture faded behind it. */
    private fun showState(title: String, detail: String?, spinner: Boolean, warning: Boolean, boxed: Boolean, dim: Boolean, waitingForMain: Boolean = false) {
        stateLayer.visibility = View.VISIBLE
        stateLayer.setBackgroundColor(if (dim) ui.color(R.color.ec_scrim_dim) else ui.color(R.color.ec_viewer_bg))
        stateCard.background = if (boxed) ui.rounded(ui.color(R.color.ec_bar_bg), 16, ui.color(R.color.ec_border)) else null
        stateSpinner.visibility = if (spinner) View.VISIBLE else View.GONE
        stateIcon.visibility = if (warning || waitingForMain) View.VISIBLE else View.GONE
        stateIcon.setImageResource(if (waitingForMain) R.drawable.ec_ic_desktop else R.drawable.ec_ic_warning)
        stateIcon.imageTintList = ColorStateList.valueOf(ui.color(if (waitingForMain) R.color.ec_link else R.color.ec_warning_icon))
        (stateTitle.layoutParams as LinearLayout.LayoutParams).topMargin = if (spinner || warning || waitingForMain) ui.dp(10) else 0
        stateTitle.text = title
        stateDetail.text = detail
        stateDetail.visibility = if (detail.isNullOrBlank()) View.GONE else View.VISIBLE
    }

    // Rendering

    private fun render() {
        if (!::root.isInitialized) return
        keyInput.bridge = if (allowRemoteInput) bridge else null
        val reason = reconnectReason
        when {
            ended != null -> stateLayer.visibility = View.GONE
            inUse -> showState(getString(R.string.extender_in_use), null, spinner = false, warning = true, boxed = true, dim = false)
            reason != null -> showState(
                getString(R.string.reconnecting, reconnectAttempts),
                reason,
                spinner = true,
                warning = false,
                boxed = true,
                dim = videoWidth > 0 && surface != null,
            )
            waitingForHost -> showState(getString(R.string.waiting_previous_screen), null, spinner = true, warning = false, boxed = false, dim = false)
            mirror && !picture.ready -> showState(
                getString(R.string.mirror_waiting),
                getString(R.string.mirror_waiting_detail, hostLabel()),
                spinner = false,
                warning = false,
                boxed = true,
                dim = false,
                waitingForMain = true,
            )
            !picture.ready -> showState(getString(R.string.connecting_to, hostLabel()), null, spinner = true, warning = false, boxed = false, dim = false)
            else -> stateLayer.visibility = View.GONE
        }
        // The bar waits for the first frame (RustDesk hides it until then).
        val ready = picture.ready && ended == null && !inUse && !freeze.active
        val helpOpen = ready && showHelp
        val barShown = ready && showBar && !keyboardVisible && !showHelp
        val keyRowShown = ready && !mirror && KeyRow.visible(keyboardVisible, keyRowPin, bridge.sticky)
        val floatingHelp = helpOpen && wide
        pill.visibility = if (barShown) View.VISIBLE else View.GONE
        helpSheet.visibility = if (helpOpen && !floatingHelp) View.VISIBLE else View.GONE
        helpCard.visibility = if (floatingHelp) View.VISIBLE else View.GONE
        // The round button sits beside the pill or the help card when the row has room,
        // else above whatever is open at the bottom.
        val fab = ui.dp(fabSize)
        val available = root.width - bars[0] - bars[2]
        val compact = !synthetic && available < ui.dp(PILL_WIDTH_DP + 50 + 24)
        modeButton.visibility = if (compact || mirror) View.GONE else View.VISIBLE
        val pillWidth = ui.dp(PILL_WIDTH_DP + when {
            mirror -> if (synthetic) -100 else -50
            synthetic || compact -> 0
            else -> 50
        })
        val fits = !barShown || pillWidth + fab + ui.dp(12 + 12 + 16) <= available
        val inline = fits && !keyRowShown && !(helpOpen && !floatingHelp)
        fabInline.visibility = if (ready && inline) View.VISIBLE else View.GONE
        fabStacked.visibility = if (ready && !inline) View.VISIBLE else View.GONE
        val (icon, label) = when {
            keyboardVisible -> R.drawable.ec_ic_keyboard_close to R.string.close_keyboard
            showHelp -> R.drawable.ec_ic_chevron_down to R.string.close_help
            else -> R.drawable.ec_ic_bar_toggle to R.string.tb_handle
        }
        for (b in listOf(fabInline, fabStacked)) {
            b.setImageResource(icon)
            b.contentDescription = getString(label)
        }
        placeBottom(floatingHelp)
        modeButton.setImageResource(if (mapper.mouseMode) R.drawable.ec_ic_mouse else R.drawable.ec_ic_touch)
        modeButton.contentDescription = getString(if (mapper.mouseMode) R.string.mouse_help else R.string.touch_help)
        ui.setPillButtonOn(moreButton, menuLayer != null)
        if (helpOpen) fillHelp(floatingHelp) else helpShownFor = null
        renderKeyRow(keyRowShown)
        renderMonitor()
        renderVirtualMouse()
    }

    /** Margins of the bottom stack for this screen shape. */
    private fun placeBottom(floatingHelp: Boolean) {
        val fab = ui.dp(fabSize)
        val edge = ui.dp(if (tablet) 20 else if (portrait) 16 else 14)
        val fabBottom = ui.dp(if (tablet) 20 else if (portrait) 20 else 14)
        (pill.layoutParams as FrameLayout.LayoutParams).setMargins(ui.dp(12), 0, 0, ui.dp(if (portrait && !tablet) 20 else if (tablet) 16 else 12))
        (fabInline.layoutParams as FrameLayout.LayoutParams).apply {
            width = fab
            height = fab
            setMargins(0, 0, edge, fabBottom)
        }
        (fabStacked.layoutParams as FrameLayout.LayoutParams).apply {
            width = fab
            height = fab
            gravity = Gravity.END
            setMargins(0, 0, edge, ui.dp(12))
        }
        val space = (root.height - imeBottom).coerceAtLeast(0)
        if (floatingHelp) {
            (helpCard.layoutParams as FrameLayout.LayoutParams).apply {
                width = minOf(ui.dp(660), root.width - bars[0] - bars[2] - ui.dp(16) - fab - edge - ui.dp(12))
                setMargins(ui.dp(16), 0, 0, ui.dp(16))
            }
            helpCard.maxHeight = (space - ui.dp(32) - bars[1]).coerceAtLeast(0)
        } else {
            helpSheet.maxHeight = (space * 0.6f).roundToInt()
        }
        barRow.requestLayout()
        fabRow.requestLayout()
    }

    private fun showToast(message: String) {
        toast.text = message
        toast.visibility = View.VISIBLE
        main.removeCallbacks(hideToast)
        main.postDelayed(hideToast, 3_500)
    }

    private val hideToast = Runnable { toast.visibility = View.GONE }

    // Key row

    private fun renderKeyRow(shown: Boolean = allowRemoteInput && ended == null && !inUse &&
        KeyRow.visible(keyboardVisible, keyRowPin, bridge.sticky)
    ) {
        if (!::keyRowView.isInitialized) return
        keyRowView.visibility = if (shown) View.VISIBLE else View.GONE
        if (!shown) {
            keyRowShownFor = null
            return
        }
        // Built again only when what it shows changed, so a key press is never cut short.
        val key = listOf(mac, keyRowFn, keyRowPin, bridge.sticky)
        if (key == keyRowShownFor) return
        keyRowShownFor = key
        // Keep the scrolled place of the more keys across a rebuild.
        val scrolled = (keyRowView.findViewWithTag<HorizontalScrollView>(TAG_MORE_KEYS))?.scrollX ?: 0
        keyRowView.removeAllViews()
        if (keyRowFn) keyRowView.addView(keyLine(KeyRow.functionKeys(), getString(R.string.function_keys)))
        val more = keyLine(KeyRow.moreKeys(mac), getString(R.string.more_keys)).apply { tag = TAG_MORE_KEYS }
        keyRowView.addView(more)
        more.post { more.scrollTo(scrolled, 0) }
        val mods = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(ui.dp(8), ui.dp(6), ui.dp(8), ui.dp(6))
        }
        fun add(view: View) {
            mods.addView(view, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ui.dp(48)).apply {
                if (mods.childCount > 0) leftMargin = ui.dp(6)
            })
        }
        for ((label, bit) in KeyRow.modifiers(mac)) {
            val on = bridge.sticky and bit != 0
            add(ui.keyCap(label, on) { bridge.toggleSticky(bit) }.apply { pressedState(this, on) })
        }
        add(ui.keyCap("Fn", keyRowFn) {
            keyRowFn = !keyRowFn
            render()
        }.apply { pressedState(this, keyRowFn) })
        mods.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        val pin = ImageButton(this).apply {
            setImageResource(R.drawable.ec_ic_pin)
            contentDescription = getString(R.string.pin_keys)
            scaleType = ImageView.ScaleType.CENTER
            ui.styleKeyCap(this, keyRowPin)
            pressedState(this, keyRowPin)
            setOnClickListener {
                keyRowPin = !keyRowPin
                render()
            }
        }
        mods.addView(pin, LinearLayout.LayoutParams(ui.dp(48), ui.dp(48)))
        keyRowView.addView(mods)
    }

    /** One scrolling row of keys under a 1 dp border. */
    private fun keyLine(keys: List<KeyRow.Key>, label: String): HorizontalScrollView = HorizontalScrollView(this).apply {
        isHorizontalScrollBarEnabled = false
        contentDescription = label
        background = android.graphics.drawable.LayerDrawable(
            arrayOf(ColorDrawable(ui.color(R.color.ec_border)), ColorDrawable(ui.color(R.color.ec_bg))),
        ).apply { setLayerInset(1, 0, 0, 0, ui.dp(1)) }
        val row = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(ui.dp(8), ui.dp(6), ui.dp(8), ui.dp(7))
        }
        for (key in keys) {
            row.addView(ui.keyCap(key.label, on = false, dim = true) { bridge.tap(key.vk, key.mods) }, LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ui.dp(48),
            ).apply { if (row.childCount > 0) leftMargin = ui.dp(6) })
        }
        addView(row)
    }

    /** Says "on" or "off" for a sticky key. */
    private fun pressedState(view: View, on: Boolean) {
        view.isSelected = on
        view.accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                info.className = android.widget.ToggleButton::class.java.name
                info.markChecked(on)
            }
        }
    }

    // Gesture help

    private fun toggleHelp() {
        showHelp = !showHelp
        render()
    }

    /** The mode switch, one card per gesture, and the virtual mouse choice in touch mode. */
    private fun fillHelp(floating: Boolean) {
        val key = mapper.mouseMode to floating
        if (helpShownFor == key) return
        helpShownFor = key
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(ui.dp(16), ui.dp(16), ui.dp(16), ui.dp(if (floating) 16 else 24))
        }
        val modes = ui.segmented(
            listOf(getString(R.string.touch_mode) to null, getString(R.string.mouse_mode) to null),
            if (mapper.mouseMode) 1 else 0,
        ) { setMouseMode(it == 1) }.apply { contentDescription = getString(R.string.input_mode) }
        val line = ui.text(
            getString(if (mapper.mouseMode) R.string.mouse_mode_line else R.string.touch_mode_line),
            if (floating) 13f else 12f,
            color = R.color.ec_muted,
        )
        if (floating) {
            val top = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
            top.addView(modes, LinearLayout.LayoutParams(ui.dp(320), ViewGroup.LayoutParams.WRAP_CONTENT))
            top.addView(line, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { leftMargin = ui.dp(12) })
            content.addView(top)
        } else {
            content.addView(modes)
            content.addView(line, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = ui.dp(12)
            })
        }
        val cards = (if (mapper.mouseMode) MOUSE_CARDS else TOUCH_CARDS).map { (title, body) ->
            ui.gestureCard(getString(title), getString(body))
        }
        content.addView(ui.grid(if (floating) 3 else 2, 8, cards), LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
        ).apply { topMargin = ui.dp(12) })
        if (!mapper.mouseMode) {
            content.addView(ui.checkRow(getString(R.string.show_virtual_mouse), null, settings.virtualMouse) {
                updateSettings(settings.copy(virtualMouse = it))
            }, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = ui.dp(8)
            })
        }
        val target = if (floating) helpCard else helpSheet
        helpSheet.removeAllViews()
        helpCard.removeAllViews()
        target.addView(content)
    }

    /** A new scale mode, saved, with the view reset to it. */
    private fun setScaleMode(mode: ScaleMode) {
        updateSettings(settings.copy(scaleMode = mode))
        canvas.scaleMode = mode
        canvas.reset()
        applyCanvas()
    }

    private fun setMouseMode(on: Boolean) {
        mapper.onCancel()
        virtualMouse?.releaseButtons()
        mapper.mouseMode = on
        updateSettings(settings.copy(mouseMode = on))
    }

    private fun updateSettings(new: ViewerSettings) {
        settings = new
        prefs.save(new)
        render()
    }

    // Virtual mouse

    private fun renderVirtualMouse() {
        val want = allowRemoteInput && settings.virtualMouse && !mapper.mouseMode && ended == null && !inUse
        val current = virtualMouse
        if (want && current == null) {
            val view = VirtualMouseView(
                this,
                onButton = { button, pressed -> mouseSink.button(button, pressed) },
                onScroll = { amount -> mouseSink.scroll(amount, false) },
            )
            root.addView(
                view,
                root.indexOfChild(stateLayer),
                FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP or Gravity.END)
                    .apply { setMargins(0, ui.dp(140), ui.dp(24), 0) },
            )
            virtualMouse = view
        } else if (!want && current != null) {
            current.releaseButtons()
            root.removeView(current)
            virtualMouse = null
        }
    }

    // Windows drawn in the viewer: the More menu, the options sheet and dialogs

    /** At most one window is open; nothing stays held on the host while it is. */
    private fun closeOpenWindows() {
        closeMore()
        closeOptions()
        closeDialog()
    }

    private fun openWindow() {
        closeOpenWindows()
        releaseInput()
        toast.visibility = View.GONE
    }

    /** A dialog card on [scrim]: [title], an optional [body], and [actions] at the end. */
    private fun showDialog(title: String, body: String?, scrim: Int, vararg actions: View) {
        openWindow()
        val layer = FrameLayout(this).apply {
            setBackgroundColor(ui.color(scrim))
            isClickable = true
        }
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = ui.rounded(ui.color(R.color.ec_card), 18, ui.color(R.color.ec_border))
            setPadding(ui.dp(18), ui.dp(20), ui.dp(10), ui.dp(10))
            isClickable = true
        }
        card.addView(ui.text(title, 18f, 600).apply { setPadding(0, 0, ui.dp(8), 0) })
        if (!body.isNullOrBlank()) {
            card.addView(ui.text(body, 14f, color = R.color.ec_control_text).apply {
                setLineSpacing(ui.dpf(6), 1f)
                setPadding(0, 0, ui.dp(8), 0)
            }, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = ui.dp(10)
            })
        }
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.END
        }
        for (a in actions) {
            row.addView(a, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                if (row.childCount > 0) leftMargin = ui.dp(2)
            })
        }
        card.addView(row, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = ui.dp(10)
        })
        val narrow = root.width in 1 until ui.dp(428)
        layer.addView(
            card,
            FrameLayout.LayoutParams(if (narrow || root.width == 0) ViewGroup.LayoutParams.MATCH_PARENT else ui.dp(400), ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.CENTER)
                .apply { setMargins(ui.dp(14), 0, ui.dp(14), 0) },
        )
        root.addView(layer, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        dialogLayer = layer
    }

    private fun closeDialog() {
        dialogLayer?.let { root.removeView(it) }
        dialogLayer = null
    }

    // More menu

    private fun showMore() {
        if (gone()) return
        openWindow()
        val layer = FrameLayout(this).apply {
            setBackgroundColor(ui.color(R.color.ec_scrim_menu))
            isClickable = true
            setOnClickListener { closeMore() }
        }
        val list = menuCard()
        if (!synthetic) {
            val note = when {
                mirror -> R.string.mirror_freeze_note
                audioOn -> R.string.freeze_note_audio
                else -> R.string.freeze_note
            }
            list.addView(menuItem(getString(R.string.freeze_picture), getString(note)) { freezePicture() })
        }
        if (!mirror) {
            if (modeButton.visibility == View.GONE) {
                list.addView(menuItem(modeButton.contentDescription.toString()) { toggleHelp() })
            }
            list.addView(menuItem(getString(R.string.insert_ctrl_alt_del), getString(R.string.insert_ctrl_alt_del_note)) {
                KeyRow.CTRL_ALT_DEL.let { bridge.tap(it.vk, it.mods) }
            })
            list.addView(menuItem(getString(R.string.insert_lock), getString(R.string.insert_lock_note)) {
                KeyRow.lockKeys(mac).let { bridge.tap(it.vk, it.mods) }
            })
        }
        list.addView(menuSeparator())
        list.addView(menuItem(getString(R.string.refresh)) { if (handle != 0L) Native.requestKeyframe(handle, displayId) })
        list.addView(menuItem(getString(R.string.reset_canvas)) {
            canvas.reset()
            applyCanvas()
        })
        if (isExtender) {
            list.addView(menuItem(getString(R.string.rotate_extender)) { rotateExtender() })
        } else {
            list.addView(menuItem(getString(R.string.lock_rotation), check = rotationLocked) {
                rotationLocked = !rotationLocked
                requestedOrientation = if (rotationLocked) {
                    ActivityInfo.SCREEN_ORIENTATION_LOCKED
                } else {
                    ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
                }
            })
        }
        val scaleName = getString(SCALE_CHOICES.first { it.second == settings.scaleMode }.first)
        lateinit var viewItem: LinearLayout
        viewItem = menuItem(getString(R.string.view_style), value = getString(R.string.submenu_value, scaleName), close = false) {
            if (viewMenu == null) showViewMenu(viewItem) else closeViewMenu()
        }
        list.addView(viewItem)
        list.addView(menuSeparator())
        if (mirror) {
            list.addView(menuItem(getString(R.string.back_to_computers), link = true) { finish() })
        } else {
            list.addView(menuItem(getString(if (isExtender) R.string.switch_to_mirror else R.string.switch_to_extend), link = true) {
                switchMode()
            })
        }
        val scroll = MaxHeightScrollView(this).apply {
            addView(list)
            background = list.background
            list.background = null
            elevation = ui.dpf(14)
            clipToOutline = true
            isClickable = true
        }
        val bottomGap = barRowBottomGap() + ui.dp(8)
        scroll.maxHeight = (root.height - bottomGap - ui.dp(12) - bars[1]).coerceAtLeast(ui.dp(96))
        layer.addView(
            scroll,
            FrameLayout.LayoutParams(minOf(ui.dp(280), root.width - ui.dp(24)), ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.START or Gravity.BOTTOM)
                .apply { setMargins(ui.dp(12) + bars[0], 0, 0, bottomGap) },
        )
        root.addView(layer, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        menuLayer = layer
        render()
    }

    /** From the screen's bottom edge to the top of the pill. */
    private fun barRowBottomGap(): Int {
        val lp = pill.layoutParams as FrameLayout.LayoutParams
        return lp.bottomMargin + (pill.height.takeIf { it > 0 } ?: ui.dp(58)) + imeBottom
    }

    /** The View submenu: Original, Fit, Fill, Custom, beside the View item. */
    private fun showViewMenu(anchor: View) {
        val layer = menuLayer ?: return
        anchor.background = ui.rounded(ui.color(R.color.ec_menu_highlight), 8)
        val list = menuCard()
        for ((label, mode) in SCALE_CHOICES) {
            list.addView(menuItem(getString(label), radio = mode == settings.scaleMode) { setScaleMode(mode) })
        }
        list.elevation = ui.dpf(14)
        val loc = IntArray(2)
        val rootLoc = IntArray(2)
        anchor.getLocationInWindow(loc)
        root.getLocationInWindow(rootLoc)
        val anchorBottom = loc[1] - rootLoc[1] + anchor.height
        layer.addView(
            list,
            FrameLayout.LayoutParams(ui.dp(160), ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.END or Gravity.BOTTOM)
                .apply { setMargins(0, 0, ui.dp(10) + bars[2], (root.height - anchorBottom).coerceAtLeast(ui.dp(12))) },
        )
        viewMenu = list
    }

    private fun closeViewMenu() {
        val sub = viewMenu ?: return
        menuLayer?.removeView(sub)
        viewMenu = null
        menuLayer?.findViewWithTag<View>(TAG_VIEW_ITEM)?.background = ui.ripple(null, ui.mask(8))
    }

    private fun closeMore() {
        val layer = menuLayer ?: return
        viewMenu = null
        root.removeView(layer)
        menuLayer = null
        render()
    }

    private fun menuCard(): LinearLayout = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        background = ui.rounded(ui.color(R.color.ec_raised), 14, ui.color(R.color.ec_border_strong))
        setPadding(ui.dp(6), ui.dp(6), ui.dp(6), ui.dp(6))
        isClickable = true
    }

    private fun menuSeparator(): View = View(this).apply {
        setBackgroundColor(ui.color(R.color.ec_border_strong))
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ui.dp(1)).apply {
            setMargins(ui.dp(8), ui.dp(4), ui.dp(8), ui.dp(4))
        }
    }

    /**
     * A menu row (min 48 dp): [title] with an optional [note] under it, a [check] box or a
     * [radio] mark before it, a [value] at the end; [link] is the accent action. Picking it
     * closes the menu unless [close] is false.
     */
    private fun menuItem(
        title: String,
        note: String? = null,
        check: Boolean? = null,
        radio: Boolean? = null,
        value: String? = null,
        link: Boolean = false,
        close: Boolean = true,
        onPick: () -> Unit,
    ): LinearLayout = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        minimumHeight = ui.dp(48)
        setPadding(ui.dp(12), ui.dp(6), ui.dp(12), ui.dp(6))
        background = ui.ripple(null, ui.mask(8))
        if (value != null) tag = TAG_VIEW_ITEM
        if (check != null) {
            addView(View(context).apply { background = ui.checkBox(check, 20, 5) }, LinearLayout.LayoutParams(ui.dp(20), ui.dp(20)).apply {
                rightMargin = ui.dp(12)
            })
        }
        if (radio != null) {
            addView(View(context).apply { background = ui.radioDot(radio, 18) }, LinearLayout.LayoutParams(ui.dp(18), ui.dp(18)).apply {
                rightMargin = ui.dp(12)
            })
        }
        val texts = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
        texts.addView(ui.text(title, 15f, if (link) 600 else 500, if (link) R.color.ec_link else R.color.ec_text))
        if (note != null) texts.addView(ui.text(note, 12f, color = R.color.ec_muted).apply { setPadding(0, ui.dp(1), 0, 0) })
        addView(texts, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        if (value != null) addView(ui.text(value, 15f, 500, R.color.ec_muted))
        isClickable = true
        accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                if (check != null || radio != null) info.markChecked(check ?: radio ?: false)
            }
        }
        setOnClickListener {
            if (close) closeMore()
            onPick()
        }
    }

    // Display options: a full-height sheet with OK

    /** RustDesk's options dialog (`remote_page.dart` 1281-1503) with what our protocol has. */
    private fun showOptions() {
        if (gone()) return
        openWindow()
        closeKeyboard()
        var restart = false
        // The display picked here applies when the sheet closes, after the old session stopped.
        var pendingDisplay: DisplayInfo? = null
        val sheet = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(ui.color(R.color.ec_bg))
            isClickable = true
            setPadding(bars[0], bars[1], bars[2], bars[3])
        }
        val header = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(ui.dp(20), 0, ui.dp(8), 0)
            background = android.graphics.drawable.LayerDrawable(
                arrayOf(ColorDrawable(ui.color(R.color.ec_border)), ColorDrawable(ui.color(R.color.ec_bg))),
            ).apply { setLayerInset(1, 0, 0, 0, ui.dp(1)) }
        }
        header.addView(ui.text(getString(R.string.options), 20f, 600))
        header.addView(ui.tag(getString(if (isExtender) R.string.mode_extend else R.string.mode_mirror)), LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.WRAP_CONTENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
        ).apply { leftMargin = ui.dp(10) })
        sheet.addView(header, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ui.dp(64)))

        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(ui.dp(20), 0, ui.dp(20), 0)
        }
        fun section(label: Int, vararg views: View) {
            if (content.childCount > 0) {
                content.addView(View(this).apply { setBackgroundColor(ui.color(R.color.ec_border)) }, LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ui.dp(1),
                ))
            }
            val box = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(0, ui.dp(16), 0, ui.dp(16))
            }
            box.addView(ui.sectionLabel(getString(label)))
            for (v in views) {
                box.addView(v, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                    topMargin = ui.dp(10)
                })
            }
            content.addView(box)
        }

        // A virtual display belongs to Extend (mode 3), not to the station's display switch.
        val screens = displays.filter { !it.isVirtual }.ifEmpty { displays }
        if (screens.size > 1 && !isExtender) {
            val row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
            fun fillDisplays() {
                row.removeAllViews()
                val chosen = pendingDisplay?.id ?: displayId
                for (d in screens) {
                    val on = d.id == chosen
                    row.addView(ui.text("${d.id + 1}", 16f, 600, if (on) R.color.ec_on_accent else R.color.ec_text).apply {
                        gravity = Gravity.CENTER
                        background = ui.ripple(
                            ui.rounded(if (on) ui.color(R.color.ec_accent) else 0, 10, ui.color(if (on) R.color.ec_accent else R.color.ec_border_strong)),
                            onLight = on,
                        )
                        isClickable = true
                        pressedState(this, on)
                        setOnClickListener {
                            pendingDisplay = d
                            fillDisplays()
                        }
                    }, LinearLayout.LayoutParams(ui.dp(56), ui.dp(48)).apply { if (row.childCount > 0) leftMargin = ui.dp(8) })
                }
            }
            fillDisplays()
            section(R.string.opt_displays, row)
        }

        val custom = SeekBar(this).apply {
            max = 995
            progress = settings.customPercent - 5
            progressTintList = ColorStateList.valueOf(ui.color(R.color.ec_accent))
            progressBackgroundTintList = ColorStateList.valueOf(ui.color(R.color.ec_border_strong))
            thumbTintList = ColorStateList.valueOf(ui.color(R.color.ec_accent))
            minimumHeight = ui.dp(48)
        }
        val customLabel = ui.text(sp = 15f, weight = 600).apply {
            gravity = Gravity.END
            fontFeatureSettings = "tnum"
        }
        val customRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = ui.dp(48)
            addView(custom, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
            addView(customLabel, LinearLayout.LayoutParams(ui.dp(64), ViewGroup.LayoutParams.WRAP_CONTENT).apply { leftMargin = ui.dp(12) })
        }
        val customRange = ui.text(getString(R.string.percent_range), 12f, color = R.color.ec_muted)
        fun showCustom() {
            val on = settings.scaleMode == ScaleMode.CUSTOM
            customRow.visibility = if (on) View.VISIBLE else View.GONE
            customRange.visibility = customRow.visibility
            customLabel.text = getString(R.string.percent, settings.customPercent)
        }
        val scales = listOf(
            getString(R.string.scale_original) to getString(R.string.scale_original_note),
            getString(R.string.scale_adaptive) to null,
            getString(R.string.scale_fill) to getString(R.string.scale_fill_note),
            getString(R.string.scale_custom) to null,
        )
        val scaleModes = SCALE_CHOICES.map { it.second }
        val scaleSeg = ui.segmented(scales, scaleModes.indexOf(settings.scaleMode).coerceAtLeast(0)) {
            setScaleMode(scaleModes[it])
            showCustom()
        }
        custom.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(bar: SeekBar, progress: Int, fromUser: Boolean) {
                if (!fromUser) return
                settings = settings.copy(customPercent = progress + 5)
                canvas.customPercent = progress + 5
                canvas.reset()
                applyCanvas()
                showCustom()
            }

            override fun onStartTrackingTouch(bar: SeekBar) {}
            override fun onStopTrackingTouch(bar: SeekBar) = prefs.save(settings)
        })
        section(R.string.opt_scale, scaleSeg, customRow, customRange)
        (customRange.layoutParams as LinearLayout.LayoutParams).topMargin = ui.dp(4)
        showCustom()

        val qualities = listOf(Quality.BEST, Quality.BALANCED, Quality.LOW)
        section(R.string.opt_quality, ui.segmented(
            listOf(
                getString(R.string.quality_best) to getString(R.string.quality_best_note),
                getString(R.string.quality_balanced) to getString(R.string.quality_balanced_note),
                getString(R.string.quality_low) to getString(R.string.quality_low_note),
            ),
            qualities.indexOf(settings.quality),
        ) {
            updateSettings(settings.copy(quality = qualities[it]))
            restart = true
        })
        val caps = listOf(FpsCap.FPS_30, FpsCap.FPS_60, FpsCap.DISPLAY)
        section(R.string.opt_fps, ui.segmented(
            listOf(getString(R.string.fps_30) to null, getString(R.string.fps_60) to null, getString(R.string.fps_display) to null),
            caps.indexOf(settings.fpsCap),
        ) {
            updateSettings(settings.copy(fpsCap = caps[it]))
            restart = true
        })
        if (isExtender) {
            val presets = listOf(ExtenderPreset.COMFORTABLE, ExtenderPreset.LARGE, ExtenderPreset.NATIVE)
            section(R.string.opt_extender_size, ui.radioList(
                listOf(
                    getString(R.string.extender_comfortable) to getString(R.string.extender_comfortable_note),
                    getString(R.string.extender_large) to getString(R.string.extender_large_note),
                    getString(R.string.extender_native) to getString(R.string.extender_native_note),
                ),
                presets.indexOf(extenderPreset),
            ) {
                extenderPreset = presets[it]
                prefs.setExtenderPreset(fingerprint, presets[it])
                restart = true
            })
        } else {
            val sizes = listOf(Resolution.NATIVE, Resolution.FIT_SCREEN, Resolution.P1080, Resolution.P720)
            section(R.string.opt_resolution, ui.radioList(
                listOf(
                    getString(R.string.res_native) to null,
                    getString(R.string.res_fit) to null,
                    getString(R.string.res_1080) to null,
                    getString(R.string.res_720) to null,
                ),
                sizes.indexOf(settings.resolution),
            ) {
                updateSettings(settings.copy(resolution = sizes[it]))
                restart = true
            })
        }
        section(R.string.opt_codec, ui.text(getString(R.string.codec_only_hevc), 14f, color = R.color.ec_control_text))

        val others = mutableListOf<View>(
            ui.checkRow(getString(R.string.show_quality_monitor), null, settings.showQualityMonitor) {
                updateSettings(settings.copy(showQualityMonitor = it))
            },
            ui.checkRow(getString(R.string.lock_canvas), getString(R.string.lock_canvas_note), canvas.locked) { canvas.locked = it },
        )
        if (!mirror) {
            if (!isExtender) others += ui.checkRow(getString(R.string.mute), null, muted) { setMuted(it) }
            others += ui.checkRow(getString(R.string.reverse_wheel), null, settings.reverseWheel) {
                updateSettings(settings.copy(reverseWheel = it))
            }
            others += ui.checkRow(getString(R.string.swap_buttons), null, settings.swapButtons) {
                updateSettings(settings.copy(swapButtons = it))
            }
            others += ui.checkRow(getString(R.string.mac_keys), getString(R.string.mac_keys_note), mac) {
                macOverride = it
                prefs.setMacHost(fingerprint, it)
                renderKeyRow()
            }
        }
        section(R.string.opt_toggles, *others.toTypedArray())
        for (v in others.drop(1)) (v.layoutParams as LinearLayout.LayoutParams).topMargin = 0

        sheet.addView(ScrollView(this).apply { addView(content) }, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        val footer = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.END
            setPadding(ui.dp(20), ui.dp(12), ui.dp(20), ui.dp(24))
            background = topBorder(R.color.ec_bg)
        }
        footer.addView(ui.primaryButton(getString(R.string.ok)) { closeOptions() })
        sheet.addView(footer, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        root.addView(sheet, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        optionsLayer = sheet
        onOptionsClosed = {
            val display = pendingDisplay?.takeIf { it.id != displayId }
            if (restart || display != null) restartSession(display)
        }
    }

    /** Close the sheet and apply what changed (a new display or new limits restart the stream). */
    private fun closeOptions() {
        val sheet = optionsLayer ?: return
        root.removeView(sheet)
        optionsLayer = null
        val apply = onOptionsClosed
        onOptionsClosed = null
        if (!gone()) {
            goImmersive()
            // A session that ended meanwhile is not started again by a changed option.
            if (ended == null && !inUse) apply?.invoke()
        }
        render()
    }

    /** Stop this session and start the other mode on the same host, through the hosts screen. */
    private fun switchMode() {
        val next = if (isExtender) Mode.MIRROR else Mode.EXTEND
        // Setups remembers the new mode only after a successful handover.
        stopSession()
        startActivity(HostsActivity.switchIntent(this, fingerprint, next))
        finish()
    }

    private fun setMuted(on: Boolean) {
        muted = on
        if (on) {
            audioThread?.quit()
            audioThread = null
        } else if (handle != 0L && audioThread == null) {
            audioThread = AudioThread(handle).also { it.start() }
        }
    }

    // Clipboard

    private fun clipboard(): ClipboardManager? = getSystemService(ClipboardManager::class.java)

    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener { sendClipboard() }

    /** This device's clipboard text to the host, once per change, never echoing the host's own. */
    private fun sendClipboard() {
        // Only while this screen is in front and focused (Android's own rule for reading).
        if (!allowRemoteInput || !resumed || !hasWindowFocus()) return
        val clip = try {
            clipboard()?.primaryClip
        } catch (e: SecurityException) {
            null
        } ?: return
        // Password managers mark secrets as sensitive: those never go to the host. The
        // extra is public from API 33, and some apps set the same key on older versions.
        if (clip.description?.extras?.getBoolean(EXTRA_IS_SENSITIVE, false) == true) return
        val text = clip.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString() ?: return
        if (text.isEmpty() || text == lastClipboard) return
        lastClipboard = text
        Native.clipboardText(handle, text)
    }

    private fun receiveClipboard(text: String) {
        if (mirror || freeze.active || text.isEmpty() || text == lastClipboard) return
        lastClipboard = text
        clipboard()?.setPrimaryClip(ClipData.newPlainText(getString(R.string.app_name), text))
    }

    // System

    private fun goImmersive() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
            window.insetsController?.let {
                it.hide(WindowInsets.Type.systemBars())
                it.systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                View.SYSTEM_UI_FLAG_FULLSCREEN or
                View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION or
                View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
        }
    }

    /** The real screen size in pixels as (long side, short side). */
    private fun screenSize(): Pair<Int, Int> {
        val (w, h) = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = windowManager.maximumWindowMetrics.bounds
            bounds.width() to bounds.height()
        } else {
            val p = Point()
            @Suppress("DEPRECATION")
            windowManager.defaultDisplay.getRealSize(p)
            p.x to p.y
        }
        return maxOf(w, h) to minOf(w, h)
    }

    private fun refreshRate(): Float {
        val rate = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            display?.refreshRate
        } else {
            @Suppress("DEPRECATION")
            windowManager.defaultDisplay.refreshRate
        }
        return rate?.takeIf { it > 0f } ?: 60f
    }

    companion object {
        private const val TAG = "EcranComun"
        const val ROLE_STATION = 0
        const val ROLE_EXTENDER = 1

        private const val EXTRA_FINGERPRINT = "fingerprint"
        private const val EXTRA_HOST_NAME = "host_name"
        private const val EXTRA_ROLE = "role"
        private const val EXTRA_DISPLAY = "display"
        private const val EXTRA_WIDTH = "width"
        private const val EXTRA_HEIGHT = "height"
        private const val EXTRA_SYNTHETIC = "synthetic"
        private const val EXTRA_CANDIDATE_IDS = "candidate_ids"
        private const val EXTRA_CANDIDATE_WIDTHS = "candidate_widths"
        private const val EXTRA_CANDIDATE_HEIGHTS = "candidate_heights"
        private const val EXTRA_EXTEND_SIZE = "extend_size"
        private const val EXTRA_ADOPT = "adopt"
        private const val EXTRA_MIRROR = "mirror"

        /** The viewer in front, if any (the setups close it or move it to another host). */
        @Volatile
        var current: java.lang.ref.WeakReference<ViewerActivity>? = null
            private set


        /** `ClipDescription.EXTRA_IS_SENSITIVE` (API 33), by value so older versions can check it. */
        private const val EXTRA_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"

        /** The compact pill has six 48 dp buttons, gaps, a divider and padding. */
        private const val PILL_WIDTH_DP = 321
        private const val TAG_MORE_KEYS = "more_keys"
        private const val TAG_VIEW_ITEM = "view_item"

        private val SCALE_CHOICES = listOf(
            R.string.scale_original to ScaleMode.ORIGINAL,
            R.string.scale_adaptive to ScaleMode.ADAPTIVE,
            R.string.scale_fill to ScaleMode.FILL,
            R.string.scale_custom to ScaleMode.CUSTOM,
        )

        private val MOUSE_BUTTONS = listOf(
            MotionEvent.BUTTON_PRIMARY to 1,
            MotionEvent.BUTTON_SECONDARY to 3,
            MotionEvent.BUTTON_TERTIARY to 2,
        )

        private val TOUCH_CARDS = listOf(
            R.string.g_tap to R.string.g_tap_touch,
            R.string.g_double_tap to R.string.g_double_tap_body,
            R.string.g_long_press to R.string.g_long_press_body,
            R.string.g_drag to R.string.g_drag_touch,
            R.string.g_two_drag to R.string.g_two_drag_body,
            R.string.g_pinch to R.string.g_pinch_body,
            R.string.g_three_drag to R.string.g_three_drag_body,
        )
        private val MOUSE_CARDS = listOf(
            R.string.g_tap to R.string.g_tap_mouse,
            R.string.g_double_tap to R.string.g_double_tap_body,
            R.string.g_long_press to R.string.g_long_press_body,
            R.string.g_two_tap to R.string.g_two_tap_body,
            R.string.g_drag to R.string.g_drag_mouse,
            R.string.g_double_drag to R.string.g_double_drag_body,
            R.string.g_two_drag to R.string.g_two_drag_body,
            R.string.g_pinch to R.string.g_pinch_body,
            R.string.g_three_drag to R.string.g_three_drag_body,
        )

        fun intent(context: Context, host: HostEntry, display: DisplayInfo, role: Int, synthetic: Boolean): Intent =
            Intent(context, ViewerActivity::class.java)
                .putExtra(EXTRA_FINGERPRINT, host.fingerprint)
                .putExtra(EXTRA_HOST_NAME, host.name)
                .putExtra(EXTRA_ROLE, role)
                .putExtra(EXTRA_DISPLAY, display.id)
                .putExtra(EXTRA_WIDTH, display.width)
                .putExtra(EXTRA_HEIGHT, display.height)
                .putExtra(EXTRA_SYNTHETIC, synthetic)

        /**
         * Mode 3: be an extra screen of [host] on the first of its virtual [displays]; the
         * others are tried when one is in use. [size] overrides the saved preset.
         */
        fun extenderIntent(context: Context, host: HostEntry, displays: List<DisplayInfo>, size: ExtenderPreset?): Intent =
            intent(context, host, displays.first(), ROLE_EXTENDER, synthetic = false)
                .putExtra(EXTRA_CANDIDATE_IDS, displays.map { it.id }.toIntArray())
                .putExtra(EXTRA_CANDIDATE_WIDTHS, displays.map { it.width }.toIntArray())
                .putExtra(EXTRA_CANDIDATE_HEIGHTS, displays.map { it.height }.toIntArray())
                .putExtra(EXTRA_EXTEND_SIZE, size?.name)

        /**
         * A viewer that takes over [handle], a session the setups already started on [display]
         * (connect before leaving). [mirror] shows the display beside its owner.
         */
        fun adoptIntent(context: Context, base: Intent, handle: Long, display: Int, mirror: Boolean): Intent =
            Intent(base).setClass(context, ViewerActivity::class.java)
                .putExtra(EXTRA_DISPLAY, display)
                .putExtra(EXTRA_ADOPT, handle)
                .putExtra(EXTRA_MIRROR, mirror)

        /** [w] x [h] scaled down (never up) to fit [maxLong] x [maxShort] in its own orientation. */
        fun fitWithin(w: Int, h: Int, maxLong: Int, maxShort: Int): Pair<Int, Int> {
            if (maxLong <= 0 || maxShort <= 0) return (w and 1.inv()).coerceAtLeast(2) to (h and 1.inv()).coerceAtLeast(2)
            val (maxW, maxH) = if (w >= h) maxLong to maxShort else maxShort to maxLong
            val scale = minOf(1.0, maxW.toDouble() / w, maxH.toDouble() / h)
            // Even sizes: decoders want them.
            return ((w * scale).toInt() and 1.inv()).coerceAtLeast(2) to ((h * scale).toInt() and 1.inv()).coerceAtLeast(2)
        }
    }
}
