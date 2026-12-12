package app.ecrancomun

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Matrix
import android.graphics.RectF
import android.content.res.ColorStateList
import android.graphics.SurfaceTexture
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.AttributeSet
import android.util.Log
import android.util.Size
import android.view.Gravity
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.TextView
import org.json.JSONObject

/**
 * Mode 2: this device as the host's microphone and camera (design `M-Mic`, `M-Mic-Land`).
 * The session subscribes to no display and is not activated; it runs only while the
 * activity is in the foreground.
 */
class PeripheralActivity : Activity() {
    private val main = Handler(Looper.getMainLooper())

    private lateinit var fingerprint: String
    private lateinit var hostName: String
    private var front = false

    private lateinit var ui: Ui
    private lateinit var root: LinearLayout
    private lateinit var header: LinearLayout
    private lateinit var title: TextView
    private lateinit var status: LinearLayout
    private lateinit var statusDot: View
    private lateinit var statusSpinner: SpinnerView
    private lateinit var statusText: TextView
    private lateinit var body: LinearLayout
    private lateinit var leftCol: LinearLayout
    private lateinit var rightCol: LinearLayout
    private lateinit var notes: LinearLayout
    private lateinit var stats: TextView
    private lateinit var preview: AspectTextureView
    private lateinit var previewFrame: FrameLayout
    private lateinit var tiles: LinearLayout
    private lateinit var micTile: ToggleTile
    private lateinit var cameraTile: ToggleTile
    private lateinit var cameraChoice: LinearLayout
    private lateinit var allowButton: TextView

    private var handle = 0L
    private var generation = 0
    private var resumed = false

    @Volatile
    private var connected = false
    @Volatile
    private var hostMic = false
    private var hostCamera: Boolean? = null
    private var textureReady = false
    private var captureSize: Size? = null

    private var eventThread: EventThread? = null
    private var micThread: MicThread? = null
    private var camera: CameraStreamer? = null

    private var startError: String? = null
    /** The reason of the last disconnect while the session reconnects. */
    private var disconnectReason: String? = null
    /** The last mic, camera or host error. */
    private var lastError: String? = null
    private var micLevel: Double? = null
    private var cameraStats: Triple<Double, Double, Long>? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        fingerprint = intent.getStringExtra(EXTRA_FINGERPRINT) ?: run {
            finish()
            return
        }
        hostName = intent.getStringExtra(EXTRA_HOST_NAME).orEmpty()
        front = intent.getStringExtra(EXTRA_CAMERA) != "back"
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        setContentView(buildLayout())
        requestMissingPermissions()
        render()
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        startSession()
    }

    override fun onPause() {
        resumed = false
        stopSession()
        super.onPause()
    }

    override fun onDestroy() {
        main.removeCallbacksAndMessages(null)
        super.onDestroy()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        layoutForOrientation()
        updatePreviewGeometry()
        render()
    }

    // Permissions

    private fun missingPermissions(): List<String> =
        listOf(Manifest.permission.CAMERA, Manifest.permission.RECORD_AUDIO)
            .filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }

    private fun requestMissingPermissions() {
        val missing = missingPermissions()
        if (missing.isNotEmpty()) requestPermissions(missing.toTypedArray(), REQUEST_PERMISSIONS)
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_PERMISSIONS) {
            apply()
            render()
        }
    }

    private fun hasPermission(permission: String) = checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

    // Session

    private fun startSession() {
        val gen = ++generation
        connected = false
        hostCamera = null
        startError = null
        disconnectReason = null
        render()
        Background.run({
            Background.ensureOpen(this)
            // No display, no video or audio from the host, not activated.
            Native.start(fingerprint, ViewerActivity.ROLE_STATION, -1, 0, 0, 0, 30, false, false, false, false)
        }) { result ->
            result.onSuccess { h ->
                if (gen != generation || !resumed) {
                    Background.execute { Native.stop(h) }
                    return@onSuccess
                }
                handle = h
                eventThread = EventThread(h) { event -> main.post { onEvent(h, event) } }.also { it.start() }
                apply()
            }.onFailure {
                if (gen == generation) {
                    startError = getString(R.string.start_failed, it.readable())
                    render()
                }
            }
        }
    }

    /** The host refuses this device: stop the session and say so (no reconnect loop). */
    private fun refused(message: String) {
        stopSession()
        disconnectReason = null
        startError = message
    }

    /** Camera, then mic and events, then the connection. */
    private fun stopSession() {
        generation++
        stopCamera()
        stopMic()
        eventThread?.quit()
        eventThread = null
        connected = false
        val h = handle
        handle = 0
        if (h != 0L) Background.execute { Native.stop(h) }
    }

    private fun onEvent(h: Long, event: JSONObject) {
        if (h != handle) return
        Log.d(TAG, "event $event")
        when (event.optString("type")) {
            "connected" -> {
                connected = true
                disconnectReason = null
                if (event.optString("host").isNotBlank()) hostName = event.optString("host")
            }
            "disconnected" -> {
                connected = false
                val reason = event.optString("reason")
                // A host that refuses this device never takes it back: stop, do not loop.
                val host = hostName.ifBlank { getString(R.string.the_host) }.replaceFirstChar { it.uppercase() }
                when (Refusal.classify(reason)) {
                    Refusal.Kind.HOST_DOES_NOT_TRUST_US -> refused(getString(R.string.refused_untrusted, host))
                    Refusal.Kind.HOST_KEY_CHANGED -> refused(getString(R.string.refused_host_key, host))
                    null -> disconnectReason = reason
                }
            }
            "capabilities" -> {
                hostMic = event.optBoolean("microphone")
                hostCamera = event.optBoolean("camera_input")
                apply()
            }
            "host_error" -> lastError = getString(R.string.host_error, event.optString("code"), event.optString("text"))
        }
        render()
    }

    /** Start or stop the mic and camera to match the toggles, permissions and host. */
    private fun apply() {
        if (handle == 0L) return
        val wantMic = micTile.isChecked && hasPermission(Manifest.permission.RECORD_AUDIO)
        if (wantMic && micThread == null) startMic() else if (!wantMic) stopMic()
        val wantCamera = cameraTile.isChecked && hasPermission(Manifest.permission.CAMERA) &&
            hostCamera == true && textureReady
        if (wantCamera && camera == null) startCamera() else if (!wantCamera) stopCamera()
        render()
    }

    private fun startMic() {
        val h = handle
        micThread = MicThread(
            context = this,
            handle = h,
            canSend = { connected && hostMic },
            onLevel = { db -> main.post { micLevel = db; renderStats() } },
            onError = { message ->
                main.post {
                    lastError = getString(R.string.mic_error, message)
                    render()
                }
            },
        ).also { it.start() }
    }

    private fun stopMic() {
        micThread?.let {
            it.quit()
            it.join(500)
        }
        micThread = null
        micLevel = null
    }

    private fun startCamera() {
        val texture = preview.surfaceTexture ?: return
        val streamer = CameraStreamer(this, handle, front, texture, { connected }, object : CameraStreamer.Listener {
            override fun onSize(size: Size, sensorOrientation: Int) {
                captureSize = size
                updatePreviewGeometry()
            }

            override fun onStats(fps: Double, kbps: Double, dropped: Long) {
                main.post {
                    cameraStats = Triple(fps, kbps, dropped)
                    renderStats()
                }
            }

            override fun onError(message: String) {
                main.post {
                    lastError = getString(R.string.camera_error, message)
                    render()
                }
            }
        })
        camera = streamer
        streamer.start()
    }

    private fun stopCamera() {
        camera?.stop()
        camera = null
        cameraStats = null
    }

    private fun flipCamera() {
        front = !front
        if (camera != null) {
            stopCamera()
            apply()
        }
        updatePreviewGeometry()
    }

    // UI

    private val landscape: Boolean get() = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE

    private fun buildLayout(): View {
        ui = Ui(this)
        root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(ui.color(R.color.ec_bg))
        }
        root.setOnApplyWindowInsetsListener { v, insets ->
            val (l, t, r, b) = systemBarInsets(insets)
            v.setPadding(l, t, r, b)
            insets
        }
        header = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        header.addView(ImageButton(this).apply {
            setImageResource(R.drawable.ec_ic_back)
            imageTintList = ColorStateList.valueOf(ui.color(R.color.ec_text))
            background = ui.ripple(null, ui.ovalMask())
            contentDescription = getString(R.string.back)
            setOnClickListener { finish() }
        }, LinearLayout.LayoutParams(ui.dp(48), ui.dp(48)))
        title = ui.text(getString(R.string.mode_mic_camera), 20f, 600)
        header.addView(title, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { leftMargin = ui.dp(4) })
        root.addView(header)

        status = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
        }
        statusDot = View(this)
        status.addView(statusDot)
        statusSpinner = SpinnerView(this, ui.color(R.color.ec_border_strong), ui.color(R.color.ec_accent), 2f)
        status.addView(statusSpinner)
        statusText = ui.text(sp = 16f, weight = 600)
        status.addView(statusText, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { leftMargin = ui.dp(10) })

        body = LinearLayout(this)
        leftCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        rightCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        allowButton = ui.primaryButton(getString(R.string.allow_access)) { requestMissingPermissions() }.apply { textSize = 15f }
        leftCol.addView(allowButton, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        notes = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        leftCol.addView(notes, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))

        // The camera needs the preview surface; it fills the space the design leaves open.
        val frame = FrameLayout(this).apply {
            background = ui.rounded(ui.color(R.color.ec_viewer_bg), 16)
            clipToOutline = true
        }
        preview = AspectTextureView(this).apply {
            surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                override fun onSurfaceTextureAvailable(st: SurfaceTexture, width: Int, height: Int) {
                    textureReady = true
                    updatePreviewGeometry()
                    apply()
                }

                override fun onSurfaceTextureSizeChanged(st: SurfaceTexture, width: Int, height: Int) {
                    updatePreviewGeometry()
                }

                override fun onSurfaceTextureDestroyed(st: SurfaceTexture): Boolean {
                    textureReady = false
                    stopCamera()
                    return true
                }

                override fun onSurfaceTextureUpdated(st: SurfaceTexture) {}
            }
        }
        frame.addView(
            preview,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER),
        )
        previewFrame = frame
        leftCol.addView(frame, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))

        tiles = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        micTile = ToggleTile(ui, R.drawable.ec_ic_mic, getString(R.string.toggle_mic), getString(R.string.toggle_on), getString(R.string.toggle_off)) { apply() }
        cameraTile = ToggleTile(ui, R.drawable.ec_ic_camera, getString(R.string.toggle_camera), getString(R.string.toggle_on), getString(R.string.toggle_off)) { apply() }
        tiles.addView(micTile)
        tiles.addView(cameraTile)
        rightCol.addView(tiles)
        cameraChoice = ui.segmented(
            listOf(getString(R.string.use_front_camera) to null, getString(R.string.use_back_camera) to null),
            if (front) 0 else 1,
            accent = false,
        ) { picked -> if ((picked == 0) != front) flipCamera() }.apply { contentDescription = getString(R.string.camera_choice) }
        rightCol.addView(cameraChoice)
        stats = ui.text(sp = 12f, color = R.color.ec_control_text, mono = true).apply {
            background = ui.rounded(ui.color(R.color.ec_card), 12, ui.color(R.color.ec_border))
            setLineSpacing(ui.dpf(4), 1f)
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_NONE
        }
        rightCol.addView(stats)
        body.addView(leftCol)
        body.addView(rightCol)
        root.addView(body, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        layoutForOrientation()
        return root
    }

    /**
     * Portrait (`M-Mic`): the status card under the title, the preview, then the toggles in
     * the thumb zone and the stats. Landscape (`M-Mic-Land`): the status in the title row,
     * the notes and preview on the left, the toggles on the right. The views move, the
     * camera's preview surface stays in place.
     */
    private fun layoutForOrientation() {
        val land = landscape
        header.setPadding(ui.dp(4), ui.dp(if (land) 4 else 8), ui.dp(if (land) 16 else 12), 0)
        header.layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ui.dp(if (land) 56 else 64))
        title.textSize = if (land) 19f else 20f
        (status.parent as? ViewGroup)?.removeView(status)
        for (i in header.childCount - 1 downTo 0) {
            val c = header.getChildAt(i)
            if (c !is ImageButton && c !== title) header.removeViewAt(i)
        }
        if (land) {
            title.layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                leftMargin = ui.dp(4)
            }
            header.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
            header.addView(status, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                leftMargin = ui.dp(8)
            })
        } else {
            title.layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { leftMargin = ui.dp(4) }
            root.addView(status, 1, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                setMargins(ui.dp(16), ui.dp(8), ui.dp(16), 0)
            })
        }
        body.orientation = if (land) LinearLayout.HORIZONTAL else LinearLayout.VERTICAL
        body.setPadding(ui.dp(16), ui.dp(12), ui.dp(16), if (land) ui.dp(16) else 0)
        leftCol.layoutParams = if (land) {
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f)
        } else {
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f)
        }
        rightCol.layoutParams = if (land) {
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f).apply { leftMargin = ui.dp(20) }
        } else {
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply { topMargin = ui.dp(12) }
        }
        val gap = ui.dp(if (land) 10 else 12)
        micTile.setCompact(land)
        cameraTile.setCompact(land)
        val tileHeight = ui.dp(if (land) 110 else 150)
        micTile.layoutParams = LinearLayout.LayoutParams(0, tileHeight, 1f)
        cameraTile.layoutParams = LinearLayout.LayoutParams(0, tileHeight, 1f).apply { leftMargin = gap }
        cameraChoice.layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = gap
        }
        stats.setPadding(ui.dp(if (land) 12 else 14), ui.dp(if (land) 10 else 12), ui.dp(if (land) 12 else 14), ui.dp(if (land) 10 else 12))
        stats.layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            setMargins(0, if (land) gap else ui.dp(16), 0, if (land) 0 else ui.dp(28))
        }
        previewFrame.layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = ui.dp(12) }
        root.requestLayout()
    }

    private fun render() {
        if (!::status.isInitialized) return
        val land = landscape
        val error = startError
        val reason = disconnectReason
        // Kind of status: 0 connected, 1 connecting, 2 reconnecting, 3 failed.
        val kind = when {
            error != null -> 3
            connected -> 0
            reason != null -> 2
            else -> 1
        }
        statusText.text = when (kind) {
            0 -> getString(R.string.connected_to, hostName)
            2 -> getString(R.string.disconnected, reason)
            3 -> error
            else -> getString(R.string.connecting_to, hostName.ifBlank { getString(R.string.the_host) })
        }
        status.background = when (kind) {
            0 -> ui.rounded(ui.color(R.color.ec_success_bg), if (land) 10 else 14, ui.color(R.color.ec_success_border))
            2 -> ui.rounded(ui.color(R.color.ec_warning_bg), if (land) 10 else 14, ui.color(R.color.ec_warning_border))
            3 -> ui.rounded(ui.color(R.color.ec_danger_bg), if (land) 10 else 14, ui.color(R.color.ec_danger_border))
            else -> ui.rounded(ui.color(R.color.ec_card), if (land) 10 else 14, ui.color(R.color.ec_border))
        }
        status.setPadding(ui.dp(if (land) 12 else 16), ui.dp(if (land) 8 else 14), ui.dp(if (land) 12 else 16), ui.dp(if (land) 8 else 14))
        statusText.textSize = if (land) 14f else 16f
        statusText.typeface = ui.inter(if (land) 500 else 600)
        statusText.setTextColor(ui.color(if (kind == 3) R.color.ec_danger_text else R.color.ec_text))
        val dot = ui.dp(if (land) 8 else 10)
        statusDot.visibility = if (kind == 0) View.VISIBLE else View.GONE
        statusDot.background = ui.oval(ui.color(R.color.ec_success_dot))
        statusDot.layoutParams = LinearLayout.LayoutParams(dot, dot)
        statusSpinner.visibility = if (kind == 1 || kind == 2) View.VISIBLE else View.GONE
        val spin = ui.dp(if (land) 14 else 18)
        statusSpinner.layoutParams = LinearLayout.LayoutParams(spin, spin)
        statusSpinner.setColors(
            ui.color(if (kind == 2) R.color.ec_warning_border else R.color.ec_border_strong),
            ui.color(if (kind == 2) R.color.ec_warning_icon else R.color.ec_accent),
        )
        (statusText.layoutParams as LinearLayout.LayoutParams).apply {
            leftMargin = if (kind == 3) 0 else ui.dp(if (land) 8 else 10)
            width = if (land) ViewGroup.LayoutParams.WRAP_CONTENT else 0
            weight = if (land) 0f else 1f
        }

        val missing = missingPermissions()
        allowButton.visibility = if (missing.isEmpty()) View.GONE else View.VISIBLE
        notes.removeAllViews()
        fun note(text: String, warning: Boolean, icon: Int = if (warning) R.drawable.ec_ic_warning else R.drawable.ec_ic_info) {
            val banner = warning && !land
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                if (banner) {
                    background = ui.rounded(ui.color(R.color.ec_warning_bg), 12, ui.color(R.color.ec_warning_border))
                    setPadding(ui.dp(14), ui.dp(12), ui.dp(14), ui.dp(12))
                }
            }
            row.addView(ui.icon(icon, if (banner) 20 else 18, if (warning) R.color.ec_warning_icon else R.color.ec_muted))
            row.addView(ui.text(text, if (banner) 14f else 13f, color = if (banner) R.color.ec_warning_text else R.color.ec_text_secondary).apply {
                setLineSpacing(ui.dpf(if (banner) 6 else 5), 1f)
            }, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { leftMargin = ui.dp(10) })
            notes.addView(row, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = ui.dp(if (notes.childCount == 0 && allowButton.visibility != View.VISIBLE) 0 else 12)
            })
        }
        if (missing.isNotEmpty()) note(getString(R.string.permissions_needed), warning = true)
        lastError?.let { note(it, warning = true) }
        if (hostCamera == true && captureSize != null && !land) {
            note(getString(R.string.hold_landscape), warning = true, icon = R.drawable.ec_ic_landscape)
        }
        if (hostCamera == false) note(getString(R.string.no_virtual_camera), warning = false)
        if (connected && !hostMic) note(getString(R.string.no_host_mic), warning = false)
        renderStats()
    }

    private fun renderStats() {
        val mic = micLevel?.let { getString(R.string.mic_level, it) } ?: getString(R.string.mic_off)
        val cam = cameraStats?.let { (fps, kbps, dropped) -> getString(R.string.camera_stats, fps, kbps, dropped) }
            ?: getString(R.string.camera_off)
        stats.text = "$mic\n$cam"
        stats.setTextColor(ui.color(if (micLevel == null && cameraStats == null) R.color.ec_muted else R.color.ec_control_text))
    }

    /**
     * Fit the preview to the capture's aspect in the current orientation, rotate the camera
     * buffer to the display, and mirror it for the front camera.
     */
    private fun updatePreviewGeometry() {
        val size = captureSize ?: return
        val rotation = currentRotation()
        val sideways = rotation == Surface.ROTATION_90 || rotation == Surface.ROTATION_270
        // The buffer is landscape; upright in portrait it is taller than wide.
        if (sideways) preview.setContentSize(size.width, size.height) else preview.setContentSize(size.height, size.width)
        preview.post {
            val vw = preview.width.toFloat()
            val vh = preview.height.toFloat()
            if (vw <= 0f || vh <= 0f) return@post
            val matrix = Matrix()
            val cx = vw / 2
            val cy = vh / 2
            if (sideways) {
                val viewRect = RectF(0f, 0f, vw, vh)
                val bufferRect = RectF(0f, 0f, size.height.toFloat(), size.width.toFloat())
                bufferRect.offset(cx - bufferRect.centerX(), cy - bufferRect.centerY())
                matrix.setRectToRect(viewRect, bufferRect, Matrix.ScaleToFit.FILL)
                val scale = maxOf(vh / size.height, vw / size.width)
                matrix.postScale(scale, scale, cx, cy)
                matrix.postRotate(90f * (rotation - 2), cx, cy)
            } else if (rotation == Surface.ROTATION_180) {
                matrix.postRotate(180f, cx, cy)
            }
            if (front) matrix.postScale(-1f, 1f, cx, cy)
            preview.setTransform(matrix)
        }
    }

    private fun currentRotation(): Int =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            display?.rotation ?: Surface.ROTATION_0
        } else {
            @Suppress("DEPRECATION")
            windowManager.defaultDisplay.rotation
        }

    companion object {
        private const val TAG = "EcranComun"
        private const val REQUEST_PERMISSIONS = 7
        private const val EXTRA_FINGERPRINT = "fingerprint"
        private const val EXTRA_HOST_NAME = "host_name"
        private const val EXTRA_CAMERA = "camera"

        /** [camera] is `front` or `back`. */
        fun intent(context: Context, host: HostEntry, camera: String = "front"): Intent =
            Intent(context, PeripheralActivity::class.java)
                .putExtra(EXTRA_FINGERPRINT, host.fingerprint)
                .putExtra(EXTRA_HOST_NAME, host.name)
                .putExtra(EXTRA_CAMERA, camera)
    }
}

/** A TextureView that measures itself to a content aspect ratio (centered by its parent). */
class AspectTextureView @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) :
    TextureView(context, attrs) {
    private var contentWidth = 16
    private var contentHeight = 9

    fun setContentSize(width: Int, height: Int) {
        if (width <= 0 || height <= 0 || (width == contentWidth && height == contentHeight)) return
        contentWidth = width
        contentHeight = height
        requestLayout()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val box = Letterbox.fit(
            MeasureSpec.getSize(widthMeasureSpec),
            MeasureSpec.getSize(heightMeasureSpec),
            contentWidth,
            contentHeight,
        )
        setMeasuredDimension(box.width, box.height)
    }
}
