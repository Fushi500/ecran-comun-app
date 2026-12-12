package app.ecrancomun

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.util.Size
import android.view.Gravity
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.SurfaceRequest
import androidx.camera.core.UseCase
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import com.google.zxing.BinaryBitmap
import com.google.zxing.LuminanceSource
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

/**
 * "Scan QR" in "Pair a host": the camera preview, read on the device by ZXing until a host's
 * pairing code ([PairQr]) shows up. It asks for the camera itself; the answer goes back to
 * [PairDialog] as the result: [RESULT_OK] with [EXTRA_CODE], [RESULT_CAMERA_OFF] when the
 * camera is refused, [RESULT_NO_CAMERA] when none starts, [RESULT_CANCELED] on Back or
 * Cancel. The camera follows this activity's lifecycle, so it closes as soon as it stops.
 */
class ScanActivity : Activity(), LifecycleOwner {
    private val registry = LifecycleRegistry(this)
    private lateinit var ui: Ui
    private lateinit var frame: FrameLayout
    private lateinit var preview: SurfaceView
    private val feed = Feed()
    private lateinit var message: TextView
    private var provider: ProcessCameraProvider? = null
    private var useCases: Array<UseCase> = emptyArray()
    private val analyzer: ExecutorService = Executors.newSingleThreadExecutor { r -> Thread(r, "ec-qr").apply { isDaemon = true } }
    private var done = false

    override fun getLifecycle(): Lifecycle = registry

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        registry.handleLifecycleEvent(Lifecycle.Event.ON_CREATE)
        setContentView(buildLayout())
        when {
            checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED -> startCamera()
            // Recreated while the request is open: its answer comes to this instance.
            savedInstanceState == null -> requestPermissions(arrayOf(Manifest.permission.CAMERA), REQUEST_CAMERA)
        }
    }

    override fun onStart() {
        super.onStart()
        registry.handleLifecycleEvent(Lifecycle.Event.ON_START)
    }

    override fun onResume() {
        super.onResume()
        registry.handleLifecycleEvent(Lifecycle.Event.ON_RESUME)
    }

    override fun onPause() {
        registry.handleLifecycleEvent(Lifecycle.Event.ON_PAUSE)
        super.onPause()
    }

    override fun onStop() {
        registry.handleLifecycleEvent(Lifecycle.Event.ON_STOP)
        super.onStop()
    }

    override fun onDestroy() {
        done = true
        feed.drop()
        provider?.unbind(*useCases)
        useCases.filterIsInstance<ImageAnalysis>().forEach { it.clearAnalyzer() }
        analyzer.shutdown()
        registry.handleLifecycleEvent(Lifecycle.Event.ON_DESTROY)
        super.onDestroy()
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != REQUEST_CAMERA) return
        if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
            startCamera()
        } else {
            setResult(RESULT_CAMERA_OFF)
            finish()
        }
    }

    private fun buildLayout(): View {
        ui = Ui(this)
        preview = SurfaceView(this).apply { holder.addCallback(feed) }
        message = ui.text(getString(R.string.scan_hint), 15f, 500).apply {
            gravity = Gravity.CENTER
            setBackgroundColor(ui.color(R.color.ec_scrim_dim))
            setPadding(ui.dp(16), ui.dp(12), ui.dp(16), ui.dp(12))
        }
        val cancel = Button(this).apply {
            text = getString(R.string.cancel)
            setOnClickListener { finish() }
        }
        val overlay = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            addView(message, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
            addView(View(context), LinearLayout.LayoutParams(0, 0, 1f))
            addView(cancel, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                bottomMargin = ui.dp(24)
            })
        }
        frame = FrameLayout(this).apply {
            setBackgroundColor(ui.color(R.color.ec_viewer_bg))
            addView(preview, FrameLayout.LayoutParams(0, 0, Gravity.CENTER))
            addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> feed.fit() }
            addView(overlay, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
            setOnApplyWindowInsetsListener { _, insets ->
                val (l, t, r, b) = systemBarInsets(insets)
                overlay.setPadding(l, t, r, b)
                insets
            }
        }
        return frame
    }

    private fun startCamera() {
        val future = ProcessCameraProvider.getInstance(this)
        future.addListener({
            if (isDestroyed || done) return@addListener
            val cameras = runCatching { future.get() }.getOrNull()
            val selector = listOf(CameraSelector.DEFAULT_BACK_CAMERA, CameraSelector.DEFAULT_FRONT_CAMERA)
                .firstOrNull { cameras != null && runCatching { cameras.hasCamera(it) }.getOrDefault(false) }
            if (cameras == null || selector == null) {
                finishWith(RESULT_NO_CAMERA)
                return@addListener
            }
            val shown = Preview.Builder().build().also { it.setSurfaceProvider(mainExecutor, feed::offer) }
            val frames = ImageAnalysis.Builder()
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .setResolutionSelector(
                    ResolutionSelector.Builder()
                        .setResolutionStrategy(
                            ResolutionStrategy(Size(1280, 720), ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER),
                        )
                        .build(),
                )
                .build()
            frames.setAnalyzer(analyzer, QrReader { text -> runOnUiThread { onCode(text) } })
            try {
                cameras.bindToLifecycle(this, selector, shown, frames)
            } catch (e: Exception) {
                finishWith(RESULT_NO_CAMERA)
                return@addListener
            }
            provider = cameras
            useCases = arrayOf(shown, frames)
        }, mainExecutor)
    }

    private fun onCode(text: String) {
        if (done || isFinishing || isDestroyed) return
        if (PairQr.parse(text) == null) {
            message.text = getString(R.string.scan_not_ours)
            message.setTextColor(ui.color(R.color.ec_warning_text))
            return
        }
        done = true
        setResult(RESULT_OK, Intent().putExtra(EXTRA_CODE, text))
        finish()
    }

    private fun finishWith(result: Int) {
        if (done) return
        done = true
        setResult(result)
        finish()
    }

    /**
     * The preview: CameraX's frames on a [SurfaceView] sized to the camera's buffer, shown
     * whole and centred. A SurfaceView turns the camera's frames upright by itself; only the
     * aspect follows [SurfaceRequest.TransformationInfo.getRotationDegrees].
     */
    private inner class Feed : SurfaceHolder.Callback {
        private var request: SurfaceRequest? = null
        private var provided = false
        private var turned = false

        fun offer(next: SurfaceRequest) {
            // A new request replaces the one before; CameraX is done with that one.
            request = null
            if (done || isDestroyed) {
                next.willNotProvideSurface()
                return
            }
            request = next
            provided = false
            next.setTransformationInfoListener(mainExecutor) { info ->
                turned = info.rotationDegrees % 180 != 0
                fit()
            }
            preview.holder.setFixedSize(next.resolution.width, next.resolution.height)
            fit()
            provide()
        }

        /** Letterboxes the preview inside the screen at the frames' upright aspect. */
        fun fit() {
            val size = request?.resolution ?: return
            val (w, h) = if (turned) size.height to size.width else size.width to size.height
            if (frame.width == 0 || frame.height == 0) return
            val scale = minOf(frame.width.toFloat() / w, frame.height.toFloat() / h)
            val params = preview.layoutParams
            val pw = (w * scale).toInt()
            val ph = (h * scale).toInt()
            if (params.width != pw || params.height != ph) {
                params.width = pw
                params.height = ph
                preview.layoutParams = params
            }
        }

        /** Hands the surface over once it exists at the buffer's size. */
        private fun provide() {
            val next = request ?: return
            val holder = preview.holder
            val size = holder.surfaceFrame
            if (provided || !holder.surface.isValid ||
                size.width() != next.resolution.width || size.height() != next.resolution.height
            ) {
                return
            }
            provided = true
            next.provideSurface(holder.surface, mainExecutor) {
                // CameraX no longer uses the surface: nothing left to hand back.
                if (request === next) request = null
            }
        }

        /** The camera no longer gets this request's surface. */
        fun drop() {
            val old = request ?: return
            request = null
            if (provided) old.invalidate() else old.willNotProvideSurface()
            provided = false
        }

        override fun surfaceCreated(holder: SurfaceHolder) {}

        override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = provide()

        // The camera stops with this activity; a new surface gets a new request.
        override fun surfaceDestroyed(holder: SurfaceHolder) = drop()
    }

    /** Reads QR codes from the luminance plane of each frame; [found] gets each text read. */
    private class QrReader(private val found: (String) -> Unit) : ImageAnalysis.Analyzer {
        private val reader = QRCodeReader()
        private var luma = ByteArray(0)

        override fun analyze(image: ImageProxy) {
            val text = try {
                read(image)
            } finally {
                image.close()
            }
            if (text != null) found(text)
        }

        private fun read(image: ImageProxy): String? {
            val plane = image.planes[0]
            val buffer = plane.buffer.apply { rewind() }
            val stride = plane.rowStride
            val needed = stride * image.height
            if (plane.pixelStride != 1 || buffer.remaining() > needed) return null
            if (luma.size < needed) luma = ByteArray(needed)
            buffer.get(luma, 0, buffer.remaining())
            val source = PlanarYUVLuminanceSource(luma, stride, image.height, 0, 0, image.width, image.height, false)
            // A light code on a dark screen reads only once inverted.
            return decode(source) ?: decode(source.invert())
        }

        private fun decode(source: LuminanceSource): String? = try {
            reader.decode(BinaryBitmap(HybridBinarizer(source))).text
        } catch (_: ReaderException) {
            null
        } catch (_: RuntimeException) {
            // A frame ZXing trips over is skipped, never a crash on the analyzer thread.
            null
        } finally {
            reader.reset()
        }
    }

    companion object {
        const val EXTRA_CODE = "code"
        const val RESULT_CAMERA_OFF = RESULT_FIRST_USER + 1
        const val RESULT_NO_CAMERA = RESULT_FIRST_USER + 2
        private const val REQUEST_CAMERA = 1

        fun intent(context: Context): Intent = Intent(context, ScanActivity::class.java)
    }
}
